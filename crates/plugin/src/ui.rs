//! 协议 2 原生插件界面模型、账号元信息、确定性账号目录键与严格白名单校验。

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use url::Url;

use crate::manifest::{Op, Translations, UI_PROTOCOL_V1, UI_PROTOCOL_V2, UI_VERSIONS};
use crate::protocol::Entry;

/// 单次 `view` JSON 响应行的最大允许字节数（256 KiB）。
pub const MAX_VIEW_JSON_BYTES: usize = 256 * 1024;
/// 单个 `view` 允许的最大块数。
pub const MAX_VIEW_BLOCKS: usize = 16;
/// 单个 `view` 跨所有表单和列表允许的最大输入项总数。
pub const MAX_VIEW_INPUTS: usize = 32;
/// 单个 `enum` 或列表每批允许的最大候选项数。
pub const MAX_CHOICE_ITEMS: usize = 100;
/// 单个多选列表一次可提交的最大项数，跨批次计数。
pub const MAX_MULTI_SELECTION: usize = 100;
/// 单个 `view.actions` 允许的最大按钮数。
pub const MAX_VIEW_ACTIONS: usize = 4;
/// `qr.payload` 允许的最大 UTF-8 字节数。
pub const MAX_QR_PAYLOAD_BYTES: usize = 2048;
/// `qr.expires_in` 允许的最小与最大秒数。
pub const MIN_QR_EXPIRES_SECS: u32 = 5;
pub const MAX_QR_EXPIRES_SECS: u32 = 600;
/// `qr.poll_ms` 宿主强制钳制的最小轮询间隔毫秒数。
pub const MIN_QR_POLL_MS: u64 = 1000;
/// `account.id` / `account.name` / `account.handle` / `account.detail` 允许的最大字节长度。
pub const MAX_ACCOUNT_FIELD_LEN: usize = 128;
const MAX_NAVIGATION_BLOCKS: usize = 3;
const MAX_NAVIGATION_TOOLS: usize = 3;
/// 第二、三栏合计与连续多选列表分别计量，字节数含 Base64 头像。
const MAX_LOADED_ITEMS: usize = 10_000;
const MAX_LOADED_BYTES: usize = 32 * 1024 * 1024;
/// 连续多选列表可返回空批次，需另限追加次数。
const MAX_MEDIA_BATCHES: usize = 10_000;
const MAX_AVATAR_BYTES: usize = 64 * 1024;
const MAX_AVATAR_EDGE: u32 = 256;
/// `list.items[].id` 允许的最大字节长度。
const MAX_LIST_ITEM_ID_LEN: usize = 128;
/// 单行标题或标签的最大字节长度。
const MAX_LABEL_LEN: usize = 256;
/// 提示和多行附文的最大字节长度。
const MAX_MULTILINE_LEN: usize = 4096;
/// 普通文本输入初值和提交值的最大 UTF-8 字节长度。
const MAX_TEXT_VALUE_LEN: usize = 4096;
/// 单次 `browse` 返回的最大候选条目数。
const MAX_BROWSE_ENTRIES: usize = 5000;

/// 计算 `scope: "account"` 账号槽在文件系统上的确定性安全子目录名：
/// `"acct-" + hex(sha256(account_id))[0..32]`（全小写 ASCII，长度恒为 37，绝不将原始 `account_id` 拼入路径）。
pub fn account_dir_key(account_id: &str) -> String {
    let digest = Sha256::digest(account_id.as_bytes());
    let mut out = String::with_capacity(37);
    out.push_str("acct-");
    for byte in &digest[..16] {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// 校验插件上报或持久化的账号标识 `account.id`（非空、`1..=128` 字节、不含首尾空白、控制字符、`/` 或 `\`）。
pub fn validate_account_id(id: &str) -> Result<(), String> {
    if id.is_empty() {
        return Err("account.id 不能为空".to_owned());
    }
    if id.trim() != id || id.chars().any(char::is_whitespace) && id.trim().is_empty() {
        return Err("account.id 不能包含首尾空白".to_owned());
    }
    if id.len() > MAX_ACCOUNT_FIELD_LEN {
        return Err(format!(
            "account.id 超过最大长度 {MAX_ACCOUNT_FIELD_LEN} 字节"
        ));
    }
    if id
        .chars()
        .any(|c| c.is_control() || matches!(c, '/' | '\\'))
    {
        return Err("account.id 不能包含控制字符或路径斜杠".to_owned());
    }
    Ok(())
}

/// 校验协议内 `flow`、入口键、字段 `key` 与 `action.id`：必须符合 `^[a-z0-9][a-z0-9_-]{0,63}$`。
pub fn validate_ui_key(value: &str, what: &str) -> Result<(), String> {
    let mut chars = value.chars();
    let first_ok = chars
        .next()
        .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    let rest_ok =
        chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_'));
    if first_ok && rest_ok && value.len() <= 64 {
        Ok(())
    } else {
        Err(format!(
            "{what} {value:?} 不合法（须匹配 ^[a-z0-9][a-z0-9_-]{{0,63}}$）"
        ))
    }
}

fn validate_single_line(
    text: &str,
    what: &str,
    allow_empty: bool,
    max_len: usize,
) -> Result<(), String> {
    if !allow_empty && text.trim().is_empty() {
        return Err(format!("{what} 不能为空"));
    }
    if text.len() > max_len {
        return Err(format!("{what} 超过最大长度 {max_len} 字节"));
    }
    if text.chars().any(char::is_control) {
        return Err(format!("{what} 不能包含换行或控制字符"));
    }
    Ok(())
}

fn validate_multiline(text: &str, what: &str, allow_tab: bool) -> Result<(), String> {
    if text.trim().is_empty() {
        return Err(format!("{what} 不能为空"));
    }
    if text.len() > MAX_MULTILINE_LEN {
        return Err(format!("{what} 超过最大长度 {MAX_MULTILINE_LEN} 字节"));
    }
    if text
        .chars()
        .any(|c| c.is_control() && c != '\n' && !(allow_tab && c == '\t'))
    {
        return Err(format!("{what} 包含不支持的控制字符"));
    }
    Ok(())
}

/// `account_required` 错误的细分原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountReason {
    /// 尚未登录任何可用账号。
    Missing,
    /// 指定账号的登录态已过期或被吊销。
    Expired,
    /// 当前账号无权限访问该受限资源，需换其他账号重试。
    Forbidden,
}

impl AccountReason {
    pub fn as_str(self) -> &'static str {
        match self {
            AccountReason::Missing => "missing",
            AccountReason::Expired => "expired",
            AccountReason::Forbidden => "forbidden",
        }
    }
}

impl fmt::Display for AccountReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `login` 会话成功结束时返回给宿主的非敏感账号展示元信息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountMeta {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Translations::is_empty")]
    pub detail_i18n: Translations,
}

impl AccountMeta {
    /// 严格校验账号展示元信息（严禁空 ID、首尾空白、路径斜杠、控制字符或超长文本）。
    pub fn validate(&self) -> Result<(), String> {
        validate_account_id(&self.id)?;
        validate_single_line(&self.name, "account.name", false, MAX_ACCOUNT_FIELD_LEN)?;
        if let Some(handle) = &self.handle {
            validate_single_line(handle, "account.handle", false, MAX_ACCOUNT_FIELD_LEN)?;
        }
        if let Some(detail) = &self.detail {
            validate_single_line(detail, "account.detail", false, MAX_ACCOUNT_FIELD_LEN)?;
        }
        Ok(())
    }
}

/// `note` 块的语气。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoteTone {
    #[default]
    Normal,
    Error,
}

/// `enum` 表单控件的单个候选项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiEnumOption {
    pub value: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Translations::is_empty")]
    pub label_i18n: Translations,
}

/// `form` 块内的输入控件定义（非敏感控件必须携带合法初值 `value`；`otp` 与 `password` 物理不存在 `value` 字段，配合 `deny_unknown_fields` 直接拒绝初值回传）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum UiField {
    Text {
        key: String,
        label: String,
        #[serde(default, skip_serializing_if = "Translations::is_empty")]
        label_i18n: Translations,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        placeholder: Option<String>,
        #[serde(default, skip_serializing_if = "Translations::is_empty")]
        placeholder_i18n: Translations,
        value: String,
        #[serde(default)]
        required: bool,
    },
    Bool {
        key: String,
        label: String,
        #[serde(default, skip_serializing_if = "Translations::is_empty")]
        label_i18n: Translations,
        value: bool,
        #[serde(default)]
        required: bool,
    },
    Enum {
        key: String,
        label: String,
        #[serde(default, skip_serializing_if = "Translations::is_empty")]
        label_i18n: Translations,
        options: Vec<UiEnumOption>,
        value: String,
        #[serde(default)]
        required: bool,
        #[serde(
            default,
            deserialize_with = "value_if_present",
            skip_serializing_if = "Option::is_none"
        )]
        on_change: Option<String>,
    },
    Otp {
        key: String,
        label: String,
        #[serde(default, skip_serializing_if = "Translations::is_empty")]
        label_i18n: Translations,
        #[serde(default = "default_otp_len")]
        length: u8,
        #[serde(default)]
        required: bool,
    },
    Password {
        key: String,
        label: String,
        #[serde(default, skip_serializing_if = "Translations::is_empty")]
        label_i18n: Translations,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        placeholder: Option<String>,
        #[serde(default, skip_serializing_if = "Translations::is_empty")]
        placeholder_i18n: Translations,
        #[serde(default)]
        required: bool,
    },
}

fn default_otp_len() -> u8 {
    6
}

impl UiField {
    pub fn key(&self) -> &str {
        match self {
            UiField::Text { key, .. }
            | UiField::Bool { key, .. }
            | UiField::Enum { key, .. }
            | UiField::Otp { key, .. }
            | UiField::Password { key, .. } => key,
        }
    }

    pub fn is_secret(&self) -> bool {
        matches!(self, UiField::Otp { .. } | UiField::Password { .. })
    }
}

/// 导航、单选和多选列表共用的条目。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiListItem {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Translations::is_empty")]
    pub title_i18n: Translations,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Translations::is_empty")]
    pub detail_i18n: Translations,
    /// 内嵌 JPEG 的标准 Base64 文本，不接受路径、URL 或显式 null。
    #[serde(
        default,
        deserialize_with = "value_if_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub avatar_jpeg: Option<String>,
    /// 导航项可在可见时请求更新头像，等待期间保留当前图片。
    #[serde(
        default,
        deserialize_with = "value_if_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub avatar_pending: Option<bool>,
    /// 仅在当前会话保留单张头像的加载错误，插件不能通过列表条目提供此字段。
    #[serde(skip)]
    pub avatar_error: Option<String>,
    /// 多选列表条目的多行附文。
    #[serde(
        default,
        deserialize_with = "value_if_present",
        skip_serializing_if = "Option::is_none"
    )]
    pub caption: Option<String>,
}

// 缺省由 serde 的 default 处理，显式传入 null 不符合字段类型。
fn value_if_present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    de: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(de).map(Some)
}

/// 协议错误拒绝整个视图。尺寸受限的 JPEG 内容损坏仅影响该条目的头像。
#[derive(Debug, thiserror::Error)]
pub enum AvatarError {
    #[error("{0}")]
    Invalid(String),
    #[error("无法解码头像：{0}")]
    Damaged(#[source] image::error::DecodingError),
}

impl UiListItem {
    /// 只在内存中解码，像素尺寸限制在解码器分配图像缓冲区前生效。
    pub fn avatar_rgba(&self) -> Result<Option<image::RgbaImage>, AvatarError> {
        use AvatarError::Invalid;
        let Some(data) = &self.avatar_jpeg else {
            return Ok(None);
        };
        if data.len() > MAX_AVATAR_BYTES.div_ceil(3) * 4 {
            return Err(Invalid("avatar_jpeg 编码过长".to_owned()));
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|_| Invalid("avatar_jpeg 须为标准 Base64".to_owned()))?;
        if bytes.len() > MAX_AVATAR_BYTES {
            return Err(Invalid(format!(
                "avatar_jpeg 解码后不能超过 {MAX_AVATAR_BYTES} 字节"
            )));
        }
        if !bytes.starts_with(&[0xff, 0xd8, 0xff]) {
            return Err(Invalid("avatar_jpeg 缺少 JPEG 文件头".to_owned()));
        }
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(MAX_AVATAR_EDGE);
        limits.max_image_height = Some(MAX_AVATAR_EDGE);
        let mut reader =
            image::ImageReader::with_format(std::io::Cursor::new(bytes), image::ImageFormat::Jpeg);
        reader.limits(limits);
        let image = reader.decode().map_err(|err| match err {
            image::ImageError::Decoding(source) => AvatarError::Damaged(source),
            err => Invalid(format!(
                "avatar_jpeg 须为宽高各不超过 {MAX_AVATAR_EDGE} 像素的 JPEG：{err}"
            )),
        })?;
        Ok(Some(image.into_rgba8()))
    }
}

/// 声明式界面视图中的一个内容块。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum UiBlock {
    Note {
        text: String,
        #[serde(default, skip_serializing_if = "Translations::is_empty")]
        text_i18n: Translations,
        #[serde(default)]
        tone: NoteTone,
    },
    Form {
        fields: Vec<UiField>,
    },
    List {
        key: String,
        label: String,
        #[serde(default, skip_serializing_if = "Translations::is_empty")]
        label_i18n: Translations,
        #[serde(deserialize_with = "object_items")]
        items: Vec<Arc<UiListItem>>,
        value: String,
    },
    Navigation {
        key: String,
        label: String,
        #[serde(default, skip_serializing_if = "Translations::is_empty")]
        label_i18n: Translations,
        #[serde(deserialize_with = "object_items")]
        items: Vec<Arc<UiListItem>>,
        #[serde(
            default,
            deserialize_with = "value_if_present",
            skip_serializing_if = "Option::is_none"
        )]
        value: Option<String>,
        /// 仅限第一栏。缺省表示条目已齐全，后续栏禁止提供此字段。
        #[serde(
            default,
            deserialize_with = "value_if_present",
            skip_serializing_if = "Option::is_none"
        )]
        pending: Option<bool>,
        /// 仅第二、三栏可继续加载，缺省表示本栏已完整。
        #[serde(
            default,
            deserialize_with = "value_if_present",
            skip_serializing_if = "Option::is_none"
        )]
        more: Option<bool>,
        /// 仅在插件返回新视图时使用。宿主交付视图前将其展开为实际条目。
        #[serde(
            default,
            deserialize_with = "value_if_present",
            skip_serializing_if = "Option::is_none"
        )]
        reuse: Option<bool>,
        /// 宿主记录已校验条目的紧凑 JSON 字节数，追加时只序列化新增部分。
        #[serde(skip)]
        loaded_bytes: usize,
        action: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        tools: Vec<UiAction>,
    },
    MultiList {
        key: String,
        label: String,
        #[serde(default, skip_serializing_if = "Translations::is_empty")]
        label_i18n: Translations,
        #[serde(deserialize_with = "object_items")]
        items: Vec<Arc<UiListItem>>,
        value: Vec<String>,
        /// 提供此字段即表示连续列表，false 表示已加载完毕。
        #[serde(
            default,
            deserialize_with = "value_if_present",
            skip_serializing_if = "Option::is_none"
        )]
        more: Option<bool>,
        /// 当前视图已成功接收的追加批次数，含空批次，不含初始列表。
        #[serde(skip)]
        progress: usize,
        #[serde(skip)]
        loaded_bytes: usize,
    },
    Qr {
        payload: String,
        expires_in: u32,
        poll_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        caption: Option<String>,
        #[serde(default, skip_serializing_if = "Translations::is_empty")]
        caption_i18n: Translations,
    },
}

/// 视图底部或导航栏的动作按钮。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiAction {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Translations::is_empty")]
    pub label_i18n: Translations,
    /// 点击该按钮时仅校验并提交的输入键数组（`[]` 表示不发送任何输入）。
    pub send: Vec<String>,
}

/// 插件返回给宿主原生渲染器的单步声明式界面快照。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiView {
    pub rev: u32,
    pub title: String,
    #[serde(default, skip_serializing_if = "Translations::is_empty")]
    pub title_i18n: Translations,
    pub blocks: Vec<UiBlock>,
    pub actions: Vec<UiAction>,
}

/// 提交校验失败（供桌面端界面直接在对应字段或底部展示提示，不向子进程发送不合法的 `submit`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiSubmitError {
    pub field_key: Option<String>,
    pub message: String,
}

enum InputSpec<'a> {
    Field(&'a UiField),
    List {
        items: &'a [Arc<UiListItem>],
        default_value: &'a str,
    },
    MultiList(&'a [Arc<UiListItem>]),
}

fn register_action<'a>(ids: &mut BTreeSet<&'a str>, id: &'a str) -> Result<(), String> {
    validate_ui_key(id, "action.id")?;
    if !ids.insert(id) {
        return Err(format!("view 中 action.id 重复：{id}"));
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ListKind {
    Single,
    Multi,
    FirstNavigation,
    Navigation,
}

fn validate_items<'a>(
    items: &'a [Arc<UiListItem>],
    key: &str,
    kind: ListKind,
    min: usize,
) -> Result<BTreeSet<&'a str>, String> {
    if !(min..=MAX_CHOICE_ITEMS).contains(&items.len()) {
        return Err(format!(
            "列表 {key} 条目数量须在 {min}..={MAX_CHOICE_ITEMS} 之间"
        ));
    }
    let mut item_ids = BTreeSet::new();
    for item in items {
        if item.id.is_empty() || item.id.len() > MAX_LIST_ITEM_ID_LEN {
            return Err(format!(
                "list.items[].id 长度须在 1..={MAX_LIST_ITEM_ID_LEN} 之间"
            ));
        }
        if item.id.chars().any(char::is_control) {
            return Err("list.items[].id 不能包含控制字符".to_owned());
        }
        validate_single_line(&item.title, "list.items[].title", false, MAX_LABEL_LEN)?;
        if let Some(detail) = &item.detail {
            validate_single_line(detail, "list.items[].detail", false, MAX_LABEL_LEN)?;
        }
        if item.avatar_pending.is_some() && kind != ListKind::Navigation {
            return Err("avatar_pending 仅适用于第二、三栏导航条目".to_owned());
        }
        if let Some(caption) = &item.caption {
            if kind != ListKind::Multi {
                return Err("caption 仅适用于多选列表条目".to_owned());
            }
            validate_multiline(caption, "multi_list.items[].caption", true)?;
        }
        if !item_ids.insert(item.id.as_str()) {
            return Err(format!("列表 {key} 条目 id 重复：{}", item.id));
        }
    }
    Ok(item_ids)
}

fn validate_avatars(items: &[Arc<UiListItem>], browse_v2: bool) -> Result<(), String> {
    for item in items.iter().filter(|item| item.avatar_jpeg.is_some()) {
        if !browse_v2 {
            return Err("avatar_jpeg 仅限界面协议第 2 版的 browse 视图使用".to_owned());
        }
        if let Err(AvatarError::Invalid(message)) = item.avatar_rgba() {
            return Err(message);
        }
    }
    Ok(())
}

fn valid_selection<'a>(
    mut values: impl Iterator<Item = Option<&'a str>>,
    items: &BTreeSet<&str>,
) -> bool {
    let mut unique = BTreeSet::new();
    values.all(|value| value.is_some_and(|item| items.contains(item) && unique.insert(item)))
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum NavigationPoll {
    Pending(bool),
    Items(#[serde(deserialize_with = "object_items")] Vec<Arc<UiListItem>>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListBatch {
    #[serde(deserialize_with = "object_items")]
    items: Vec<Arc<UiListItem>>,
    more: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AvatarBatch {
    #[serde(deserialize_with = "object_items")]
    items: Vec<AvatarUpdate>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AvatarUpdate {
    id: String,
    #[serde(default, deserialize_with = "value_if_present")]
    avatar_jpeg: Option<String>,
    #[serde(default, deserialize_with = "value_if_present")]
    pending: Option<bool>,
    #[serde(default, deserialize_with = "value_if_present")]
    error: Option<String>,
}

// serde 默认也接受按字段顺序排列的数组，所有列表入口均只接受对象条目。
fn object_items<'de, D: serde::Deserializer<'de>, T: serde::de::DeserializeOwned>(
    de: D,
) -> Result<Vec<T>, D::Error> {
    Vec::<serde_json::Value>::deserialize(de)?
        .into_iter()
        .map(|value| {
            if !value.is_object() {
                return Err(serde::de::Error::custom("items 中每个条目必须为对象"));
            }
            serde_json::from_value(value).map_err(serde::de::Error::custom)
        })
        .collect()
}

fn parse_batch<T: serde::de::DeserializeOwned>(
    raw_len: usize,
    ok: serde_json::Value,
    event: &str,
) -> Result<T, String> {
    check_view_size(raw_len, &format!("{event} 响应"))?;
    if !ok.is_object() {
        return Err(format!("{event} 的 ok 必须为对象"));
    }
    serde_json::from_value(ok).map_err(|err| format!("{event} 的 ok 载荷结构不符合白名单：{err}"))
}

fn items_size(items: &[Arc<UiListItem>]) -> Result<usize, String> {
    serde_json::to_vec(items)
        .map(|bytes| bytes.len())
        .map_err(|err| format!("序列化列表条目失败：{err}"))
}

fn same_parent(current: &UiBlock, previous: &UiBlock) -> bool {
    matches!(
        (current, previous),
        (
            UiBlock::Navigation { key, value, .. },
            UiBlock::Navigation { key: old_key, value: old_value, .. }
        ) if key == old_key && value == old_value
    )
}

impl UiView {
    /// 是否仍有导航条目可追加。后续请求优先补齐最深的导航栏。
    pub fn navigation_more(&self) -> bool {
        self.next_batch(ListKind::Navigation).is_some()
    }

    /// 连续多选列表是否仍有内容可加载，与导航栏分别请求。
    pub fn media_more(&self) -> bool {
        self.next_batch(ListKind::Multi).is_some()
    }

    /// 返回块位置、键、已接收的条目数及可选的追加批次数。
    pub(crate) fn next_batch(&self, kind: ListKind) -> Option<(usize, &str, usize, Option<usize>)> {
        self.blocks
            .iter()
            .enumerate()
            .rev()
            .find_map(|(idx, block)| match block {
                UiBlock::Navigation {
                    key,
                    items,
                    more: Some(true),
                    ..
                } if kind == ListKind::Navigation => Some((idx, key.as_str(), items.len(), None)),
                UiBlock::MultiList {
                    key,
                    items,
                    more: Some(true),
                    progress,
                    ..
                } if kind == ListKind::Multi => {
                    Some((idx, key.as_str(), items.len(), Some(*progress)))
                }
                _ => None,
            })
    }

    fn check_navigation_limits(&self) -> Result<(), String> {
        let mut rows = 0;
        let mut bytes = 0;
        for block in self.blocks.iter().skip(1) {
            let UiBlock::Navigation {
                items,
                loaded_bytes,
                ..
            } = block
            else {
                break;
            };
            rows += items.len();
            bytes += loaded_bytes;
        }
        if rows > MAX_LOADED_ITEMS || bytes > MAX_LOADED_BYTES {
            return Err(format!(
                "导航列表累计不能超过 {MAX_LOADED_ITEMS} 项或 {MAX_LOADED_BYTES} 字节"
            ));
        }
        Ok(())
    }

    /// 只从同一会话的上版视图复用已校验的行，不能从插件输入中取得复用资格。
    fn resolve_lists(&mut self, previous: Option<&Self>) -> Result<Vec<usize>, String> {
        if let Some(UiBlock::MultiList {
            items,
            more: Some(_),
            loaded_bytes,
            ..
        }) = self.blocks.last_mut()
        {
            *loaded_bytes = items_size(items)?;
        }
        let mut reused = Vec::new();
        for idx in 1..self.blocks.len().min(MAX_NAVIGATION_BLOCKS) {
            let (parents, tail) = self.blocks.split_at_mut(idx);
            let UiBlock::Navigation {
                key,
                action,
                more,
                reuse,
                items,
                loaded_bytes,
                ..
            } = &mut tail[0]
            else {
                break;
            };
            if reuse.take() != Some(true) {
                *loaded_bytes = items_size(items)?;
                continue;
            }
            if !items.is_empty() {
                return Err("复用导航列表时 items 必须为空数组".to_owned());
            }
            let Some(old) = previous else {
                return Err("首次打开视图不能复用导航列表".to_owned());
            };
            let Some(UiBlock::Navigation {
                key: old_key,
                action: old_action,
                more: old_more,
                items: old_items,
                loaded_bytes: old_bytes,
                ..
            }) = old.blocks.get(idx)
            else {
                return Err("上一版视图中没有对应的导航栏".to_owned());
            };
            if key != old_key
                || action != old_action
                || more.unwrap_or(false) != old_more.unwrap_or(false)
                || !parents
                    .iter()
                    .zip(&old.blocks)
                    .all(|(now, before)| same_parent(now, before))
            {
                return Err("导航栏、上级选择或加载状态发生变化，无法复用列表".to_owned());
            }
            items.clone_from(old_items);
            *loaded_bytes = *old_bytes;
            reused.push(idx);
        }
        self.check_navigation_limits()?;
        Ok(reused)
    }

    pub(crate) fn append_batch(
        &self,
        idx: usize,
        raw_len: usize,
        ok: serde_json::Value,
    ) -> Result<Self, String> {
        let batch: ListBatch = parse_batch(raw_len, ok, "browse.extend")?;
        let mut view = self.clone();
        let (kind, key, items, more, loaded_bytes) = match &mut view.blocks[idx] {
            UiBlock::Navigation {
                items,
                key,
                more,
                loaded_bytes,
                ..
            } => (ListKind::Navigation, key, items, more, loaded_bytes),
            UiBlock::MultiList {
                items,
                key,
                more,
                loaded_bytes,
                progress,
                ..
            } => {
                *progress += 1;
                if *progress > MAX_MEDIA_BATCHES || (*progress == MAX_MEDIA_BATCHES && batch.more) {
                    return Err(format!("多选列表最多允许追加 {MAX_MEDIA_BATCHES} 批"));
                }
                (ListKind::Multi, key, items, more, loaded_bytes)
            }
            _ => unreachable!("追加请求只会指向当前可继续加载的列表"),
        };
        let min = usize::from(kind == ListKind::Navigation && batch.more);
        let ids = validate_items(&batch.items, key, kind, min)?;
        if !ids.is_empty() && items.iter().any(|item| ids.contains(item.id.as_str())) {
            return Err("追加的条目 ID 与已加载的条目重复".to_owned());
        }
        if !batch.items.is_empty() {
            validate_avatars(&batch.items, true)?;
            // 合并两个数组时移除一对方括号。已有条目时还要增加一个分隔逗号。
            *loaded_bytes += items_size(&batch.items)? - 2 + usize::from(!items.is_empty());
            items.extend(batch.items);
        }
        *more = Some(batch.more);
        if kind == ListKind::Navigation {
            view.check_navigation_limits()?;
        } else if items.len() > MAX_LOADED_ITEMS || *loaded_bytes > MAX_LOADED_BYTES {
            return Err(format!(
                "多选列表累计不能超过 {MAX_LOADED_ITEMS} 项或 {MAX_LOADED_BYTES} 字节"
            ));
        }
        Ok(view)
    }

    /// 首栏正在同步时，宿主可在同一版视图上请求补齐条目。
    pub fn navigation_pending(&self) -> bool {
        matches!(
            self.blocks.first(),
            Some(UiBlock::Navigation {
                pending: Some(true),
                ..
            })
        )
    }

    /// 仅替换首栏条目。用户可在同步期间选择任何已展示的 ID，已显示的标题和头像必须保持不变。
    pub(crate) fn navigation_update(
        &self,
        raw_len: usize,
        ok: serde_json::Value,
    ) -> Result<Option<Self>, String> {
        let next = match parse_batch(raw_len, ok, "browse.poll")? {
            NavigationPoll::Pending(true) => return Ok(None),
            NavigationPoll::Pending(false) => {
                return Err("browse.poll 的 pending 只能为 true".to_owned());
            }
            NavigationPoll::Items(items) => items,
        };
        let mut view = self.clone();
        let Some(UiBlock::Navigation {
            key,
            items,
            pending,
            ..
        }) = view.blocks.first_mut()
        else {
            unreachable!("仅首栏声明同步时才能轮询")
        };
        validate_items(&next, key, ListKind::FirstNavigation, 0)?;
        // 同一版视图复用已校验的头像，不允许同步时替换或新增图片。
        let mut previous: BTreeMap<_, _> =
            items.iter().map(|item| (item.id.as_str(), item)).collect();
        for item in &next {
            if let Some(old) = previous.remove(item.id.as_str()) {
                if item.title != old.title
                    || item.title_i18n != old.title_i18n
                    || item.avatar_jpeg != old.avatar_jpeg
                {
                    return Err("同步首栏不能更改已有条目的标题或头像".to_owned());
                }
            } else if item.avatar_jpeg.is_some() {
                return Err("同步首栏时新增条目不能带头像".to_owned());
            }
        }
        if !previous.is_empty() {
            return Err("同步首栏不能移除或替换已有条目".to_owned());
        }
        // 其余字段沿用已校验的视图。保留了所有原 ID，因此当前选择仍有效。
        *items = next;
        *pending = Some(false);
        view.check_snapshot_size()?;
        Ok(Some(view))
    }

    // 通过追加扩展的列表单独计量，不重复计入首栏快照。
    fn check_snapshot_size(&self) -> Result<(), String> {
        let mut snapshot = self.clone();
        for block in snapshot.blocks.iter_mut().skip(1) {
            if let UiBlock::Navigation { items, .. }
            | UiBlock::MultiList {
                items,
                more: Some(_),
                ..
            } = block
            {
                items.clear();
            }
        }
        let merged =
            serde_json::to_vec(&snapshot).map_err(|err| format!("序列化导航视图失败：{err}"))?;
        check_view_size(merged.len(), "补齐后的视图")
    }

    /// 对照当前视图检查头像请求，返回所有待加载 ID 所在的导航块位置。
    pub fn avatar_target(&self, key: &str, ids: &[String]) -> Result<usize, String> {
        if !(1..=2).contains(&ids.len()) || (ids.len() == 2 && ids[0] == ids[1]) {
            return Err("每次只能请求 1 至 2 个不同的导航头像".to_owned());
        }
        self.blocks
            .iter()
            .position(|block| {
                matches!(block, UiBlock::Navigation { key: name, items, .. }
                if name == key && ids.iter().all(|id| items.iter().any(|item|
                    item.id == *id && item.avatar_pending == Some(true))))
            })
            .ok_or_else(|| "只有当前导航栏中等待加载的头像可以请求".to_owned())
    }

    pub(crate) fn avatar_update(
        &self,
        idx: usize,
        ids: &[String],
        raw_len: usize,
        ok: serde_json::Value,
    ) -> Result<Self, String> {
        let batch: AvatarBatch = parse_batch(raw_len, ok, "browse.avatars")?;
        if batch.items.len() != ids.len()
            || !ids
                .iter()
                .all(|id| batch.items.iter().any(|update| update.id == *id))
        {
            return Err("头像响应须恰好包含所有请求的 ID".to_owned());
        }
        let mut view = self.clone();
        let UiBlock::Navigation {
            items,
            loaded_bytes,
            ..
        } = &mut view.blocks[idx]
        else {
            unreachable!("头像请求只会指向已检查的导航栏")
        };
        for update in batch.items {
            if let Some(error) = &update.error {
                validate_single_line(error, "avatars.items[].error", false, MAX_LABEL_LEN)?;
                if update.pending.is_some() || update.avatar_jpeg.is_some() {
                    return Err("头像加载失败时不能同时返回 pending 或 avatar_jpeg".to_owned());
                }
            }
            if update.pending == Some(true) {
                if update.avatar_jpeg.is_some() {
                    return Err("等待加载的头像不能同时返回图片".to_owned());
                }
                continue;
            }
            let row = items
                .iter_mut()
                .find(|row| row.id == update.id)
                .expect("响应 ID 已与当前请求逐项匹配");
            let old_size = items_size(std::slice::from_ref(row))?;
            let item = Arc::make_mut(row);
            item.avatar_pending = None;
            item.avatar_error = update.error;
            if let Some(jpeg) = update.avatar_jpeg {
                let previous = item.avatar_jpeg.replace(jpeg);
                match item.avatar_rgba() {
                    Ok(_) => {}
                    Err(AvatarError::Invalid(message)) => return Err(message),
                    Err(AvatarError::Damaged(_)) => {
                        item.avatar_jpeg = previous;
                        item.avatar_error = Some("头像文件已损坏".to_owned());
                    }
                }
            }
            *loaded_bytes = *loaded_bytes + items_size(std::slice::from_ref(row))? - old_size;
        }
        view.check_navigation_limits()?;
        Ok(view)
    }

    /// 返回视图中的唯一 `qr` 块（若有）：`(payload, expires_in_secs, effective_poll_ms, caption, caption_i18n)`。
    pub fn qr_block(&self) -> Option<(&str, u32, u64, Option<&str>, &Translations)> {
        self.blocks.iter().find_map(|block| match block {
            UiBlock::Qr {
                payload,
                expires_in,
                poll_ms,
                caption,
                caption_i18n,
            } => Some((
                payload.as_str(),
                *expires_in,
                (*poll_ms).max(MIN_QR_POLL_MS),
                caption.as_deref(),
                caption_i18n,
            )),
            _ => None,
        })
    }

    /// 仅校验界面协议第 1 版的视图。
    pub fn validate(&self, op: Op, prev_rev: u32) -> Result<(), String> {
        self.validate_for_ui(op, prev_rev, UI_PROTOCOL_V1)
    }

    /// 按已协商的界面协议版本、操作种类和上一版视图编号检查完整视图。
    pub fn validate_for_ui(&self, op: Op, prev_rev: u32, ui_version: u32) -> Result<(), String> {
        self.validate_view(op, prev_rev, ui_version, &[])
    }

    fn validate_view(
        &self,
        op: Op,
        prev_rev: u32,
        ui_version: u32,
        reused: &[usize],
    ) -> Result<(), String> {
        if !UI_VERSIONS.contains(&ui_version) {
            return Err(format!("不支持界面协议版本 {ui_version}"));
        }
        let browse_v2 = op == Op::Browse && ui_version == UI_PROTOCOL_V2;
        let expected_rev = prev_rev
            .checked_add(1)
            .ok_or_else(|| "view.rev 超出上限".to_owned())?;
        if self.rev != expected_rev {
            return Err(format!(
                "view.rev 必须严格等于上一版加 1（期望 {expected_rev}，收到 {}）",
                self.rev
            ));
        }
        validate_single_line(&self.title, "view.title", false, MAX_LABEL_LEN)?;
        if self.blocks.is_empty() || self.blocks.len() > MAX_VIEW_BLOCKS {
            return Err(format!(
                "view.blocks 数量须在 1..={MAX_VIEW_BLOCKS} 之间（收到 {}）",
                self.blocks.len()
            ));
        }

        let mut qr_count = 0usize;
        let mut input_keys = BTreeSet::new();
        let mut action_ids = BTreeSet::new();
        let mut nav_keys = BTreeSet::new();
        let mut nav_enabled = false;

        for (idx, block) in self.blocks.iter().enumerate() {
            match block {
                UiBlock::Note { text, .. } => {
                    validate_multiline(text, "note.text", false)?;
                }
                UiBlock::Qr {
                    payload,
                    expires_in,
                    caption,
                    ..
                } => {
                    if op == Op::Browse {
                        return Err("browse 会话禁止返回 qr 二维码块".to_owned());
                    }
                    qr_count += 1;
                    if qr_count > 1 {
                        return Err("单个 view 至多包含 1 个 qr 块".to_owned());
                    }
                    if payload.is_empty() || payload.len() > MAX_QR_PAYLOAD_BYTES {
                        return Err(format!(
                            "qr.payload 字节数须在 1..={MAX_QR_PAYLOAD_BYTES} 之间"
                        ));
                    }
                    if payload.chars().any(char::is_control) {
                        return Err("qr.payload 不能包含控制字符".to_owned());
                    }
                    if !(*expires_in >= MIN_QR_EXPIRES_SECS && *expires_in <= MAX_QR_EXPIRES_SECS) {
                        return Err(format!(
                            "qr.expires_in 须在 {MIN_QR_EXPIRES_SECS}..={MAX_QR_EXPIRES_SECS} 秒之间（收到 {expires_in}）"
                        ));
                    }
                    if let Some(cap) = caption {
                        validate_single_line(cap, "qr.caption", false, MAX_LABEL_LEN)?;
                    }
                }
                UiBlock::Form { fields } => {
                    if fields.is_empty() {
                        return Err("form.fields 不能为空".to_owned());
                    }
                    if input_keys.len() + fields.len() > MAX_VIEW_INPUTS {
                        return Err(format!("单个 view 输入项总数不能超过 {MAX_VIEW_INPUTS}"));
                    }
                    for field in fields {
                        if op == Op::Browse && field.is_secret() {
                            return Err("browse 会话禁止使用 otp 或 password 控件".to_owned());
                        }
                        let key = field.key();
                        validate_ui_key(key, "form.fields[].key")?;
                        if !input_keys.insert(key) {
                            return Err(format!("view 输入项 key 重复：{key}"));
                        }
                        match field {
                            UiField::Text {
                                label,
                                placeholder,
                                value,
                                ..
                            } => {
                                validate_single_line(label, "text.label", false, MAX_LABEL_LEN)?;
                                if let Some(ph) = placeholder {
                                    validate_single_line(
                                        ph,
                                        "text.placeholder",
                                        true,
                                        MAX_LABEL_LEN,
                                    )?;
                                }
                                validate_single_line(
                                    value,
                                    "text.value",
                                    true,
                                    MAX_TEXT_VALUE_LEN,
                                )?;
                            }
                            UiField::Bool { label, .. } => {
                                validate_single_line(label, "bool.label", false, MAX_LABEL_LEN)?;
                            }
                            UiField::Enum {
                                label,
                                options,
                                value,
                                on_change,
                                ..
                            } => {
                                if let Some(id) = on_change {
                                    if !browse_v2 {
                                        return Err(
                                            "enum.on_change 仅限界面协议第 2 版的 browse 视图使用"
                                                .to_owned(),
                                        );
                                    }
                                    if !self.actions.iter().any(|action| {
                                        action.id == *id
                                            && action.send.iter().any(|field| field == key)
                                    }) {
                                        return Err(format!(
                                            "enum ({key}) 的 on_change 必须引用提交该字段的操作"
                                        ));
                                    }
                                }
                                validate_single_line(label, "enum.label", false, MAX_LABEL_LEN)?;
                                if options.is_empty() || options.len() > MAX_CHOICE_ITEMS {
                                    return Err(format!(
                                        "enum.options 数量须在 1..={MAX_CHOICE_ITEMS} 之间"
                                    ));
                                }
                                let mut opt_vals = BTreeSet::new();
                                for opt in options {
                                    validate_single_line(
                                        &opt.value,
                                        "enum.options[].value",
                                        false,
                                        MAX_LABEL_LEN,
                                    )?;
                                    validate_single_line(
                                        &opt.label,
                                        "enum.options[].label",
                                        false,
                                        MAX_LABEL_LEN,
                                    )?;
                                    if !opt_vals.insert(opt.value.as_str()) {
                                        return Err(format!(
                                            "enum ({key}) 选项 value 重复：{}",
                                            opt.value
                                        ));
                                    }
                                }
                                if !opt_vals.contains(value.as_str()) {
                                    return Err(format!(
                                        "enum ({key}) 初值 {value:?} 不在 options 中"
                                    ));
                                }
                            }
                            UiField::Otp { label, length, .. } => {
                                validate_single_line(label, "otp.label", false, MAX_LABEL_LEN)?;
                                if !(4..=12).contains(length) {
                                    return Err(format!(
                                        "otp ({key}) 的 length 须在 4..=12 之间（收到 {length}）"
                                    ));
                                }
                            }
                            UiField::Password {
                                label, placeholder, ..
                            } => {
                                validate_single_line(
                                    label,
                                    "password.label",
                                    false,
                                    MAX_LABEL_LEN,
                                )?;
                                if let Some(ph) = placeholder {
                                    validate_single_line(
                                        ph,
                                        "password.placeholder",
                                        true,
                                        MAX_LABEL_LEN,
                                    )?;
                                }
                            }
                        }
                    }
                }
                UiBlock::List {
                    key, label, items, ..
                }
                | UiBlock::MultiList {
                    key, label, items, ..
                }
                | UiBlock::Navigation {
                    key, label, items, ..
                } => {
                    if !browse_v2 && !matches!(block, UiBlock::List { .. }) {
                        return Err(
                            "导航和多选列表仅限界面协议第 2 版的 browse 视图使用".to_owned()
                        );
                    }
                    validate_ui_key(key, "list.key")?;
                    if !input_keys.insert(key.as_str()) {
                        return Err(format!("view 输入项 key 重复：{key}"));
                    }
                    if input_keys.len() > MAX_VIEW_INPUTS {
                        return Err(format!("单个 view 输入项总数不能超过 {MAX_VIEW_INPUTS}"));
                    }
                    validate_single_line(label, "list.label", false, MAX_LABEL_LEN)?;
                    let (kind, min, selection) = match block {
                        UiBlock::Navigation {
                            value,
                            pending,
                            more,
                            reuse,
                            action,
                            tools,
                            ..
                        } => {
                            if idx == 0 && (more.is_some() || reuse.is_some()) {
                                return Err("首个导航块不能声明 more 或 reuse".to_owned());
                            }
                            if *reuse == Some(true) {
                                return Err("复用导航列表需要上一版视图".to_owned());
                            }
                            if idx != 0 && pending.is_some() {
                                return Err("仅首个导航块可以声明 pending".to_owned());
                            }
                            if idx != nav_keys.len() || idx >= MAX_NAVIGATION_BLOCKS {
                                return Err(format!(
                                    "导航块须位于视图开头，最多允许 {MAX_NAVIGATION_BLOCKS} 个"
                                ));
                            }
                            nav_keys.insert(key.as_str());
                            nav_enabled |= !items.is_empty() || !tools.is_empty();
                            register_action(&mut action_ids, action)?;
                            if tools.len() > MAX_NAVIGATION_TOOLS {
                                return Err(format!(
                                    "每个导航块至多允许 {MAX_NAVIGATION_TOOLS} 个工具按钮"
                                ));
                            }
                            for tool in tools {
                                register_action(&mut action_ids, &tool.id)?;
                                validate_single_line(
                                    &tool.label,
                                    "navigation.tools[].label",
                                    false,
                                    MAX_LABEL_LEN,
                                )?;
                                if !tool.send.is_empty() {
                                    return Err("导航工具按钮的 send 必须为空".to_owned());
                                }
                            }
                            let kind = if idx == 0 {
                                ListKind::FirstNavigation
                            } else {
                                ListKind::Navigation
                            };
                            (kind, 0, value.as_slice())
                        }
                        UiBlock::MultiList { value, more, .. } => {
                            if more.is_some()
                                && (idx + 1 != self.blocks.len() || nav_keys.len() > 2)
                            {
                                return Err(
                                    "连续多选列表必须位于视图末尾，且最多搭配两个导航栏".to_owned()
                                );
                            }
                            (
                                ListKind::Multi,
                                usize::from(more.is_none()),
                                value.as_slice(),
                            )
                        }
                        UiBlock::List { value, .. } => {
                            (ListKind::Single, 1, std::slice::from_ref(value))
                        }
                        _ => unreachable!("只有列表块参与选中项校验"),
                    };
                    let valid = if reused.contains(&idx) {
                        // 复用只适用于单选导航，已有 ID 和头像都已校验。
                        selection
                            .iter()
                            .all(|id| items.iter().any(|item| &item.id == id))
                    } else {
                        let ids = validate_items(items, key, kind, min)?;
                        validate_avatars(items, browse_v2)?;
                        valid_selection(selection.iter().map(|id| Some(id.as_str())), &ids)
                    };
                    if !valid {
                        return Err(format!("列表 {key} 的初值重复或不在候选项中"));
                    }
                }
            }
        }

        if self.actions.len() > MAX_VIEW_ACTIONS {
            return Err(format!(
                "view.actions 最多允许 {MAX_VIEW_ACTIONS} 个（收到 {}）",
                self.actions.len()
            ));
        }
        if qr_count == 0 && !nav_enabled && self.actions.is_empty() {
            return Err("缺少可操作的导航、二维码或操作按钮".to_owned());
        }
        for action in &self.actions {
            register_action(&mut action_ids, &action.id)?;
            validate_single_line(&action.label, "actions[].label", false, MAX_LABEL_LEN)?;
            let mut seen_send = BTreeSet::new();
            for k in &action.send {
                if nav_keys.contains(k.as_str()) {
                    return Err(format!("操作 {} 的 send 不能引用导航字段 {k}", action.id));
                }
                if !input_keys.contains(k.as_str()) {
                    return Err(format!(
                        "action ({}) 的 send 引用了当前视图不存在的输入项 key {k:?}",
                        action.id
                    ));
                }
                if !seen_send.insert(k.as_str()) {
                    return Err(format!(
                        "action ({}) 的 send 中重复包含 key {k:?}",
                        action.id
                    ));
                }
            }
        }
        Ok(())
    }

    /// 绑定到枚举选择的操作由控件触发，不再单独显示按钮。
    pub fn is_change_action(&self, action: &str) -> bool {
        self.blocks.iter().any(|block| {
            matches!(block, UiBlock::Form { fields } if fields.iter().any(|field| {
                matches!(field, UiField::Enum {on_change: Some(id), ..} if id == action)
            }))
        })
    }

    /// 导航动作只发送选中项，工具按钮不带输入，其余动作按 `send` 校验并裁剪 `values`。
    ///
    /// 特别契约：`password` 字段的必填判断仅检查 `!value.is_empty()`，绝不调用 `.trim()` 剥离首尾空格。
    pub fn prepare_submission(
        &self,
        action_id: &str,
        raw_inputs: &BTreeMap<String, serde_json::Value>,
    ) -> Result<BTreeMap<String, serde_json::Value>, UiSubmitError> {
        for block in &self.blocks {
            let UiBlock::Navigation {
                key,
                items,
                action,
                tools,
                ..
            } = block
            else {
                break;
            };
            if action == action_id {
                let selected = raw_inputs
                    .get(key)
                    .and_then(serde_json::Value::as_str)
                    .filter(|id| items.iter().any(|item| item.id == *id))
                    .ok_or_else(|| UiSubmitError {
                        field_key: Some(key.clone()),
                        message: format!("导航 {key} 选择的值不在候选项中"),
                    })?;
                return Ok(BTreeMap::from([(
                    key.clone(),
                    serde_json::Value::from(selected),
                )]));
            }
            if tools.iter().any(|tool| tool.id == action_id) {
                return Ok(BTreeMap::new());
            }
        }
        let Some(action) = self.actions.iter().find(|a| a.id == action_id) else {
            return Err(UiSubmitError {
                field_key: None,
                message: format!("未知操作按钮 {action_id}"),
            });
        };

        let mut specs: Vec<(&str, InputSpec<'_>)> = Vec::new();
        for block in &self.blocks {
            match block {
                UiBlock::Form { fields } => {
                    for field in fields {
                        specs.push((field.key(), InputSpec::Field(field)));
                    }
                }
                UiBlock::List {
                    key, items, value, ..
                } => {
                    specs.push((
                        key.as_str(),
                        InputSpec::List {
                            items,
                            default_value: value.as_str(),
                        },
                    ));
                }
                UiBlock::MultiList { key, items, .. } => {
                    specs.push((key.as_str(), InputSpec::MultiList(items)));
                }
                UiBlock::Note { .. } | UiBlock::Qr { .. } | UiBlock::Navigation { .. } => {}
            }
        }

        let target_keys: BTreeSet<&str> = action.send.iter().map(String::as_str).collect();

        let mut out = BTreeMap::new();
        for (key, spec) in specs {
            if !target_keys.contains(key) {
                continue;
            }
            match spec {
                InputSpec::Field(UiField::Text {
                    value: default_val,
                    required,
                    ..
                }) => {
                    let text = match raw_inputs.get(key) {
                        Some(serde_json::Value::String(s)) => s.clone(),
                        None => default_val.clone(),
                        Some(_) => {
                            return Err(UiSubmitError {
                                field_key: Some(key.to_owned()),
                                message: format!("字段 {key} 须为字符串"),
                            });
                        }
                    };
                    validate_single_line(&text, &format!("字段 {key}"), true, MAX_TEXT_VALUE_LEN)
                        .map_err(|message| UiSubmitError {
                        field_key: Some(key.to_owned()),
                        message,
                    })?;
                    if *required && text.trim().is_empty() {
                        return Err(UiSubmitError {
                            field_key: Some(key.to_owned()),
                            message: format!("请填写必填项 {key}"),
                        });
                    }
                    out.insert(key.to_owned(), serde_json::Value::String(text));
                }
                InputSpec::Field(UiField::Password { required, .. }) => {
                    let text = match raw_inputs.get(key) {
                        Some(serde_json::Value::String(s)) => s.clone(),
                        None => String::new(),
                        Some(_) => {
                            return Err(UiSubmitError {
                                field_key: Some(key.to_owned()),
                                message: format!("密码字段 {key} 须为字符串"),
                            });
                        }
                    };
                    if text.chars().any(|c| matches!(c, '\r' | '\n' | '\0')) {
                        return Err(UiSubmitError {
                            field_key: Some(key.to_owned()),
                            message: format!("密码字段 {key} 不能包含换行或空字符"),
                        });
                    }
                    // 密码可能合法包含首尾空格，禁止对其做 trim
                    if *required && text.is_empty() {
                        return Err(UiSubmitError {
                            field_key: Some(key.to_owned()),
                            message: "请输入密码".to_owned(),
                        });
                    }
                    out.insert(key.to_owned(), serde_json::Value::String(text));
                }
                InputSpec::Field(UiField::Otp {
                    length, required, ..
                }) => {
                    let text = match raw_inputs.get(key) {
                        Some(serde_json::Value::String(s)) => s.trim().to_owned(),
                        None => String::new(),
                        Some(_) => {
                            return Err(UiSubmitError {
                                field_key: Some(key.to_owned()),
                                message: format!("验证码字段 {key} 须为字符串"),
                            });
                        }
                    };
                    if text.chars().any(char::is_control) {
                        return Err(UiSubmitError {
                            field_key: Some(key.to_owned()),
                            message: format!("验证码字段 {key} 不能包含控制字符"),
                        });
                    }
                    if *required && text.is_empty() {
                        return Err(UiSubmitError {
                            field_key: Some(key.to_owned()),
                            message: "请输入验证码".to_owned(),
                        });
                    }
                    if !text.is_empty() && text.chars().count() > usize::from(*length) {
                        return Err(UiSubmitError {
                            field_key: Some(key.to_owned()),
                            message: format!("验证码最多 {length} 位"),
                        });
                    }
                    out.insert(key.to_owned(), serde_json::Value::String(text));
                }
                InputSpec::Field(UiField::Bool {
                    value: default_val, ..
                }) => {
                    let b = match raw_inputs.get(key) {
                        Some(serde_json::Value::Bool(v)) => *v,
                        None => *default_val,
                        Some(_) => {
                            return Err(UiSubmitError {
                                field_key: Some(key.to_owned()),
                                message: format!("开关字段 {key} 须为布尔值"),
                            });
                        }
                    };
                    out.insert(key.to_owned(), serde_json::Value::Bool(b));
                }
                InputSpec::Field(UiField::Enum {
                    options,
                    value: default_val,
                    ..
                }) => {
                    let chosen = match raw_inputs.get(key) {
                        Some(serde_json::Value::String(s)) => s.clone(),
                        None => default_val.clone(),
                        Some(_) => {
                            return Err(UiSubmitError {
                                field_key: Some(key.to_owned()),
                                message: format!("选项字段 {key} 须为字符串"),
                            });
                        }
                    };
                    if !options.iter().any(|opt| opt.value == chosen) {
                        return Err(UiSubmitError {
                            field_key: Some(key.to_owned()),
                            message: format!("字段 {key} 选择的值不在候选项中"),
                        });
                    }
                    out.insert(key.to_owned(), serde_json::Value::String(chosen));
                }
                InputSpec::MultiList(items) => {
                    let error = || UiSubmitError {
                        field_key: Some(key.to_owned()),
                        message: format!(
                            "多选列表 {key} 须选择 1 至 {MAX_MULTI_SELECTION} 个不同的候选项"
                        ),
                    };
                    let selected = raw_inputs
                        .get(key)
                        .and_then(serde_json::Value::as_array)
                        .filter(|values| {
                            (1..=MAX_MULTI_SELECTION).contains(&values.len())
                                && values.len() <= items.len()
                        })
                        .ok_or_else(error)?;
                    let ids = items.iter().map(|i| i.id.as_str()).collect();
                    if !valid_selection(selected.iter().map(serde_json::Value::as_str), &ids) {
                        return Err(error());
                    }
                    out.insert(key.to_owned(), serde_json::Value::Array(selected.clone()));
                }
                InputSpec::List {
                    items,
                    default_value,
                } => {
                    let chosen = match raw_inputs.get(key) {
                        Some(serde_json::Value::String(s)) => s.clone(),
                        None => default_value.to_owned(),
                        Some(_) => {
                            return Err(UiSubmitError {
                                field_key: Some(key.to_owned()),
                                message: format!("列表字段 {key} 须为字符串"),
                            });
                        }
                    };
                    if !items.iter().any(|item| item.id == chosen) {
                        return Err(UiSubmitError {
                            field_key: Some(key.to_owned()),
                            message: "请先在列表中选择一项".to_owned(),
                        });
                    }
                    out.insert(key.to_owned(), serde_json::Value::String(chosen));
                }
            }
        }
        Ok(out)
    }
}

/// `login` 会话单步成功响应的三种合法形态（严格三选一）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginStep {
    View(UiView),
    Pending,
    Account(AccountMeta),
}

/// `browse` 会话单步成功响应的两种合法形态（严格二选一）。
#[derive(Debug, Clone, PartialEq)]
pub enum BrowseStep {
    View(UiView),
    Entries(Vec<Entry>),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLoginOk {
    #[serde(default)]
    view: Option<UiView>,
    #[serde(default)]
    pending: Option<bool>,
    #[serde(default)]
    account: Option<AccountMeta>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawBrowseOk {
    #[serde(default)]
    view: Option<UiView>,
    #[serde(default)]
    entries: Option<Vec<Entry>>,
}

fn check_view_size(raw_bytes_len: usize, what: &str) -> Result<(), String> {
    if raw_bytes_len > MAX_VIEW_JSON_BYTES {
        return Err(format!(
            "{what}超出 {MAX_VIEW_JSON_BYTES} 字节上限（实际 {raw_bytes_len} 字节）"
        ));
    }
    Ok(())
}

/// 解析并校验 `login` 单步 `ok` 载荷（含 256 KiB 原始字节上限与 `rev == prev_rev + 1` 严格递增校验）。
pub fn parse_login_step(
    raw_bytes_len: usize,
    ok: serde_json::Value,
    prev_rev: u32,
    is_poll: bool,
) -> Result<LoginStep, String> {
    check_view_size(raw_bytes_len, "login 响应")?;
    let parsed: RawLoginOk = serde_json::from_value(ok)
        .map_err(|err| format!("login 的 ok 载荷结构不符合白名单：{err}"))?;
    match (parsed.view, parsed.pending, parsed.account) {
        (Some(view), None, None) => {
            view.validate(Op::Login, prev_rev)?;
            Ok(LoginStep::View(view))
        }
        (None, Some(true), None) => {
            if !is_poll {
                return Err("login 仅在 poll 事件下允许返回 pending: true".to_owned());
            }
            Ok(LoginStep::Pending)
        }
        (None, None, Some(account)) => {
            account.validate()?;
            Ok(LoginStep::Account(account))
        }
        _ => Err("login 的 ok 须恰好为 { view }、{ pending: true } 或 { account } 之一".to_owned()),
    }
}

/// 解析并校验 `browse` 单步 `ok` 载荷（严禁 `qr`/`otp`/`password` 控件；`entries` 非空且仅限 `http`/`https` 地址）。
pub fn parse_browse_step(
    raw_bytes_len: usize,
    ok: serde_json::Value,
    prev_rev: u32,
) -> Result<BrowseStep, String> {
    parse_browse_step_for_ui(raw_bytes_len, ok, prev_rev, UI_PROTOCOL_V1)
}

/// 按当前插件握手确认的界面协议校验浏览视图。
pub fn parse_browse_step_for_ui(
    raw_bytes_len: usize,
    ok: serde_json::Value,
    prev_rev: u32,
    ui_version: u32,
) -> Result<BrowseStep, String> {
    parse_browse_reply(raw_bytes_len, ok, prev_rev, ui_version, None)
}

pub(crate) fn parse_browse_reply(
    raw_bytes_len: usize,
    ok: serde_json::Value,
    prev_rev: u32,
    ui_version: u32,
    previous: Option<&UiView>,
) -> Result<BrowseStep, String> {
    check_view_size(raw_bytes_len, "browse 响应")?;
    let parsed: RawBrowseOk = serde_json::from_value(ok)
        .map_err(|err| format!("browse 的 ok 载荷结构不符合白名单：{err}"))?;
    match (parsed.view, parsed.entries) {
        (Some(mut view), None) => {
            let reused = view.resolve_lists(previous)?;
            view.validate_view(Op::Browse, prev_rev, ui_version, &reused)?;
            Ok(BrowseStep::View(view))
        }
        (None, Some(entries)) => {
            validate_browse_entries(&entries)?;
            Ok(BrowseStep::Entries(entries))
        }
        _ => Err("browse 的 ok 须恰好为 { view } 或 { entries } 之一".to_owned()),
    }
}

fn validate_browse_entries(entries: &[Entry]) -> Result<(), String> {
    if entries.is_empty() {
        return Err("browse 返回的 entries 不能为空".to_owned());
    }
    if entries.len() > MAX_BROWSE_ENTRIES {
        return Err(format!(
            "browse 返回的 entries 条目数超出 {MAX_BROWSE_ENTRIES} 上限"
        ));
    }
    for (idx, entry) in entries.iter().enumerate() {
        let Some(entry_url) = entry.url.as_deref() else {
            return Err(format!("entries[{idx}].url 不能为空"));
        };
        let raw_url = entry_url.trim();
        if raw_url.is_empty() || raw_url != entry_url {
            return Err(format!("entries[{idx}].url 不能为空或含首尾空白"));
        }
        let parsed =
            Url::parse(raw_url).map_err(|err| format!("entries[{idx}].url 不是合法 URL：{err}"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(format!(
                "entries[{idx}].url 仅允许 http:// 或 https://（收到 {}://）",
                parsed.scheme()
            ));
        }
        if let Some(dur) = entry.duration
            && (!dur.is_finite() || dur < 0.0)
        {
            return Err(format!("entries[{idx}].duration 须为非负有限浮点数"));
        }
        if let Some(id) = &entry.id
            && (id.trim().is_empty() || id.chars().any(char::is_control))
        {
            return Err(format!("entries[{idx}].id 不能全空白或包含控制字符"));
        }
        if let Some(title) = &entry.title
            && (title.trim().is_empty() || title.chars().any(char::is_control))
        {
            return Err(format!("entries[{idx}].title 不能全空白或包含控制字符"));
        }
        if let Some(checksum) = &entry.expected_checksum
            && crate::protocol::normalize_expected_checksum(checksum).is_none()
        {
            return Err(format!(
                "entries[{idx}].expected_checksum 须为合法的 sha256 或 md5 十六进制校验值"
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn account_dir_key_is_deterministic_fixed_length_ascii_and_id_rejects_slashes() {
        let k1 = account_dir_key("12345678");
        assert_eq!(k1.len(), 37);
        assert!(k1.starts_with("acct-"));
        assert!(k1[5..].chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));
        assert_eq!(k1, account_dir_key("12345678"));
        assert_ne!(k1, account_dir_key("../escape"));

        assert!(validate_account_id("123456789").is_ok());
        assert!(validate_account_id(" 123 ").is_err());
        assert!(validate_account_id("../escape").is_err());
        assert!(validate_account_id("a\\b").is_err());
    }

    #[test]
    fn login_view_enforces_whitelist_rev_secret_no_initial_value_and_password_untrimmed() {
        let valid = json!({
            "view": {
                "rev": 1,
                "title": "登录账号",
                "blocks": [
                    { "type": "note", "text": "第一行\n第二行" },
                    {
                        "type": "form",
                        "fields": [
                            { "type": "text", "key": "phone", "label": "手机号", "value": "", "required": true },
                            { "type": "password", "key": "pwd", "label": "密码", "required": true },
                            { "type": "otp", "key": "code", "label": "验证码", "length": 6 }
                        ]
                    }
                ],
                "actions": [
                    { "id": "send_code", "label": "发送验证码", "send": ["phone"] },
                    { "id": "submit_all", "label": "登录", "send": ["phone", "pwd", "code"] },
                    { "id": "switch_mode", "label": "换一种方式", "send": [] }
                ]
            }
        });
        let raw_len = valid.to_string().len();
        let LoginStep::View(view) = parse_login_step(raw_len, valid, 0, false).unwrap() else {
            panic!("应解析为 View");
        };

        // send 子集仅校验并携带 phone，不要求必填的 pwd
        let mut inputs = BTreeMap::new();
        inputs.insert("phone".to_owned(), json!(" +8613800000000 "));
        let sub = view.prepare_submission("send_code", &inputs).unwrap();
        assert_eq!(sub.len(), 1);
        assert_eq!(sub.get("phone"), Some(&json!(" +8613800000000 ")));

        // send: [] 不提交任何输入（即便密码框已有输入）
        inputs.insert("pwd".to_owned(), json!("  leading-and-trailing  "));
        let empty_sub = view.prepare_submission("switch_mode", &inputs).unwrap();
        assert!(empty_sub.is_empty());

        // password 保留首尾空格，且全空格密码在 required: true 时合法通过（不 trim）
        let full = view.prepare_submission("submit_all", &inputs).unwrap();
        assert_eq!(full.get("pwd"), Some(&json!("  leading-and-trailing  ")));
        assert_eq!(full.get("code"), Some(&json!("")));

        // rev 重复或跳号均拒绝
        for bad_rev in [1, 3] {
            let skipped = json!({
                "view": {
                    "rev": bad_rev,
                    "title": "异常版本",
                    "blocks": [{ "type": "note", "text": "提示" }],
                    "actions": [{ "id": "next", "label": "继续", "send": [] }]
                }
            });
            assert!(parse_login_step(100, skipped, 1, false).is_err());
        }

        // password / otp 携带初始 value 须被 deny_unknown_fields 拒绝
        for bad_secret in [
            json!({
                "view": {
                    "rev": 1, "title": "泄漏",
                    "blocks": [{
                        "type": "form",
                        "fields": [{ "type": "password", "key": "p", "label": "密码", "value": "leak" }]
                    }],
                    "actions": [{ "id": "ok", "label": "确定", "send": ["p"] }]
                }
            }),
            json!({
                "view": {
                    "rev": 1, "title": "泄漏",
                    "blocks": [{
                        "type": "form",
                        "fields": [{ "type": "otp", "key": "c", "label": "验证码", "value": "123456" }]
                    }],
                    "actions": [{ "id": "ok", "label": "确定", "send": ["c"] }]
                }
            }),
        ] {
            assert!(parse_login_step(200, bad_secret, 0, false).is_err());
        }
    }

    #[test]
    fn navigation_and_multi_list_enforce_action_scope_and_selection() {
        let nav = |key: &str| {
            json!({
                "type":"navigation", "key":key, "label":"目录", "action": format!("open_{key}"),
                "items":[{"id":"a", "title":"目录 A"}]
            })
        };
        let multi = json!({
            "type":"multi_list", "key":"files", "label":"文件", "value":[],
            "items":[{"id":"a", "title":"A"}]
        });
        let import = json!({"id":"import", "label":"导入", "send":["files"]});
        let view = |blocks, actions| json!({"view":{"rev":1, "title":"浏览", "blocks":blocks, "actions":actions}});
        let check = |data: serde_json::Value| {
            parse_browse_step_for_ui(data.to_string().len(), data, 0, UI_PROTOCOL_V2)
        };
        let mut empty = nav("empty");
        empty["items"] = json!([]);
        assert!(check(view(json!([empty]), json!([]))).is_err());
        let tool = json!({"id":"refresh", "label":"刷新", "send":[]});
        empty["tools"] = json!([tool]);
        assert!(check(view(json!([empty]), json!([]))).is_ok());

        let mut valid = view(
            json!([nav("one"), nav("two"), nav("three"), multi]),
            json!([import]),
        );
        valid["view"]["blocks"][0]["value"] = json!("a");
        assert!(check(valid.clone()).is_ok());
        for data in [
            view(json!([nav("one")]), json!([])),
            view(json!([multi]), json!([import])),
        ] {
            assert!(check(data.clone()).is_ok());
            assert!(parse_browse_step(1024, data.clone(), 0).is_err());
            assert!(parse_login_step(1024, data, 0, false).is_err());
        }
        for (field, value) in [
            ("/view/actions/0/id", json!("open_two")),
            ("/view/actions/0/send", json!(["one"])),
            ("/view/blocks/0/action", json!("open_two")),
            ("/view/blocks/0/value", json!(null)),
            ("/view/blocks/0/value", json!("absent")),
            ("/view/blocks/3/value", json!(["a", "a"])),
            ("/view/blocks/3/value", json!(["absent"])),
            ("/view/blocks/3/items", json!([])),
            ("/view/blocks/3/items", json!([["a", "A"]])),
            ("/view/blocks/1/items", json!([["a", "A"]])),
            ("/view/blocks/3/key", json!("one")),
            ("/view/blocks/3", nav("four")),
            ("/view/blocks", json!([multi, nav("one")])),
        ] {
            let mut invalid = valid.clone();
            *invalid.pointer_mut(field).unwrap() = value;
            if field == "/view/blocks/3" {
                invalid["view"]["actions"] = json!([]);
            }
            assert!(check(invalid).is_err(), "{field}");
        }
        for bad_tool in [
            json!({"id":"open_one","label":"刷新","send":[]}),
            json!({"id":"refresh","label":"刷新","send":["files"]}),
            json!({"id":"import","label":"刷新","send":[]}),
        ] {
            let mut invalid = valid.clone();
            invalid["view"]["blocks"][0]["tools"] = json!([bad_tool]);
            assert!(check(invalid).is_err());
        }
    }

    #[test]
    fn browse_filters_and_continuous_results_are_scoped_and_bounded() {
        let parse = |data: serde_json::Value| {
            parse_browse_step_for_ui(data.to_string().len(), data, 0, UI_PROTOCOL_V2)
        };
        let form = json!({"type":"form","fields":[
            {"type":"enum","key":"kind","label":"类型","value":"all","on_change":"apply",
             "options":[{"value":"all","label":"全部"}]}
        ]});
        let mut data = json!({"view":{"rev":1,"title":"媒体","blocks":[form],
                       "actions":[{"id":"apply","label":"筛选","send":["kind"]}]}});
        assert!(parse(data.clone()).is_ok());
        assert!(parse_browse_step(512, data.clone(), 0).is_err());
        assert!(parse_login_step(512, data.clone(), 0, false).is_err());
        for (path, value) in [
            ("/view/actions/0/send", json!([])),
            ("/view/blocks/0/fields/0/on_change", json!(null)),
            ("/view/blocks/0/fields/0/on_change", json!("missing")),
        ] {
            let mut bad = data.clone();
            *bad.pointer_mut(path).unwrap() = value;
            assert!(parse(bad).is_err(), "{path}");
        }
        let nav = |key: &str| {
            json!({"type":"navigation", "key":key, "action":key, "label":"目录",
            "items":[{"id":"a","title":"A"}]})
        };
        let media = json!({"type":"multi_list","key":"media","label":"文件","items":[],"value":[],"more":true});
        data["view"]["blocks"] = json!([form, media]);
        let BrowseStep::View(mut view) = parse(data.clone()).unwrap() else {
            panic!("应打开列表")
        };
        assert!(view.is_change_action("apply"));
        let bad_blocks = [
            json!([media, form]),
            json!([nav("a"), nav("b"), nav("c"), form, media]),
        ];
        for blocks in bad_blocks {
            let mut bad = data.clone();
            bad["view"]["blocks"] = blocks;
            assert!(parse(bad).is_err());
        }
        for (field, value) in [
            ("more", json!(null)),
            ("progress", json!(1)),
            ("items", json!([["a", "A"]])),
            ("loaded_bytes", json!(0)),
        ] {
            let mut bad = data.clone();
            bad["view"]["blocks"][1][field] = value;
            assert!(parse(bad).is_err(), "{field}");
        }
        let item = json!({"id":"photo","title":"春游","caption":"地点\t山谷\n天气晴"});
        for (field, value) in [
            ("caption", json!(null)),
            ("caption", json!(" \t\n")),
            ("caption", json!("a\u{0}b")),
            ("caption", json!("中".repeat(1366))),
            ("avatar_pending", json!(false)),
        ] {
            let mut bad = item.clone();
            bad[field] = value;
            let batch = json!({"items":[bad],"more":false});
            assert!(
                view.append_batch(1, batch.to_string().len(), batch)
                    .is_err(),
                "{field}"
            );
        }
        let batch = json!({"items":[item],"more":false});
        let append = |v: &UiView| v.append_batch(1, batch.to_string().len(), batch.clone());
        let extended = append(&view).unwrap();
        assert!(!extended.media_more());
        let UiBlock::MultiList { loaded_bytes, .. } = &mut view.blocks[1] else {
            unreachable!()
        };
        *loaded_bytes = MAX_LOADED_BYTES;
        assert!(append(&view).is_err());
        let UiBlock::MultiList {
            loaded_bytes,
            progress,
            ..
        } = &mut view.blocks[1]
        else {
            unreachable!()
        };
        *loaded_bytes = 2;
        *progress = MAX_MEDIA_BATCHES - 1;
        assert!(
            view.append_batch(1, 24, json!({"items":[],"more":true}))
                .is_err()
        );
        assert!(append(&view).is_ok());
    }

    #[test]
    fn avatar_updates_accept_only_requested_pending_rows() {
        let data = json!({"view":{"rev":1,"title":"浏览","actions":[],"blocks":[
            {"type":"navigation","key":"folders","label":"目录","action":"pick","items":[{"id":"a","title":"A"}]},
            {"type":"navigation","key":"albums","label":"相册","action":"open","items":[
                {"id":"a","title":"A","avatar_pending":true},{"id":"b","title":"B","avatar_pending":true},
                {"id":"c","title":"C"}]}
        ]}});
        let parse = |data: serde_json::Value| {
            parse_browse_step_for_ui(data.to_string().len(), data, 0, UI_PROTOCOL_V2)
        };
        for (idx, field, value) in [
            (0, "avatar_pending", json!(true)),
            (1, "avatar_pending", json!(null)),
            (1, "avatar_error", json!("伪造错误")),
            (1, "caption", json!("不允许附文")),
        ] {
            let mut bad = data.clone();
            bad["view"]["blocks"][idx]["items"][0][field] = value;
            assert!(parse(bad).is_err());
        }
        let BrowseStep::View(view) = parse(data).unwrap() else {
            panic!("应保留导航")
        };
        for ids in [
            vec![],
            vec!["a", "a"],
            vec!["a", "b", "c"],
            vec!["a", "c"],
            vec!["missing"],
        ] {
            assert!(
                view.avatar_target(
                    "albums",
                    &ids.into_iter().map(str::to_owned).collect::<Vec<_>>()
                )
                .is_err()
            );
        }
        let ids = ["a".to_owned(), "b".to_owned()];
        assert!(view.avatar_target("folders", &ids).is_err());
        let idx = view.avatar_target("albums", &ids).unwrap();
        for bad in [
            json!({"items":[{"id":"a"}]}),
            json!({"items":[{"id":"a"},{"id":"a"}]}),
            json!({"items":[{"id":"a"},{"id":"c"}]}),
            json!({"items":[{"id":"a"},{"id":"b","title":"篡改"}]}),
            json!({"items":[{"id":"a"},{"id":"b","pending":null}]}),
            json!({"items":[{"id":"a"},{"id":"b","error":null}]}),
            json!({"items":[{"id":"a"},{"id":"b","error":" \t"}]}),
            json!({"items":[{"id":"a"},{"id":"b","error":"坏\n图"}]}),
            json!({"items":[{"id":"a"},{"id":"b","error":"错".repeat(86)}]}),
            json!({"items":[{"id":"a"},{"id":"b","error":"损坏","pending":false}]}),
            json!({"items":[{"id":"a"},{"id":"b","error":"损坏","avatar_jpeg":"invalid"}]}),
            json!({"items":[{"id":"a"},{"id":"b","avatar_jpeg":null}]}),
            json!({"items":[{"id":"a"},{"id":"b","avatar_jpeg":"invalid"}]}),
            json!({"items":[{"id":"a"},{"id":"b","pending":true,"avatar_jpeg":"invalid"}]}),
            json!({"items":[{"id":"a"},{"id":"b"}],"more":false}),
            json!({"items":[["a"],["b"]]}),
        ] {
            assert!(
                view.avatar_update(idx, &ids, bad.to_string().len(), bad.clone())
                    .is_err(),
                "{bad}"
            );
        }
        assert!(
            view.avatar_update(
                idx,
                &ids,
                MAX_VIEW_JSON_BYTES + 1,
                json!({"items":[{"id":"a"},{"id":"b"}]})
            )
            .is_err()
        );
    }

    #[test]
    fn first_navigation_poll_rejects_non_additive_changes_and_oversized_merges() {
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut jpeg)
            .encode_image(&image::RgbImage::new(8, 8))
            .unwrap();
        let item = json!({
            "id": "a", "title": "目录", "title_i18n": {"en":"Folder"},
            "avatar_jpeg": base64::engine::general_purpose::STANDARD.encode(jpeg)
        });
        let payload = json!({"view":{
            "rev": 1, "title": "浏览", "actions": [],
            "blocks": [
                {"type":"navigation","key":"folders","label":"目录","items":[item],"action":"pick","pending":true},
                {"type":"navigation","key":"files","label":"文件","items":[],"action":"open"}
            ]
        }});
        let parse = |data: serde_json::Value| {
            parse_browse_step_for_ui(data.to_string().len(), data, 0, UI_PROTOCOL_V2)
        };
        for (index, value) in [
            (0, json!(null)),
            (0, json!("yes")),
            (1, json!(true)),
            (1, json!(false)),
        ] {
            let mut invalid = payload.clone();
            invalid["view"]["blocks"][index]["pending"] = value;
            assert!(parse(invalid).is_err());
        }
        let BrowseStep::View(view) = parse(payload.clone()).unwrap() else {
            panic!("应保留目录视图")
        };
        assert!(view.navigation_pending());
        let check = |data: serde_json::Value| view.navigation_update(data.to_string().len(), data);
        assert!(check(json!({"items":[item]})).unwrap().is_some());
        for invalid in [
            json!({"pending":false}),
            json!({"pending":true,"items":null}),
            json!({"items":[item],"pending":true}),
            json!({"items":[item],"rev":1}),
            json!({"items":[]}),
            json!({"items":[item,item]}),
            json!({"items":[item,["b","B"]]}),
            json!({"view":payload["view"]}),
        ] {
            assert!(check(invalid.clone()).is_err(), "{invalid}");
        }
        for (field, value) in [
            ("title", json!("另一个目录")),
            ("title_i18n", json!({"en":"Other"})),
            ("avatar_jpeg", json!("another-avatar")),
            ("detail", json!("非法\n内容")),
        ] {
            let mut changed = item.clone();
            changed[field] = value;
            assert!(check(json!({"items":[changed]})).is_err(), "{field}");
        }
        let mut extra = item.clone();
        extra["id"] = json!("b");
        assert!(check(json!({"items":[item,extra]})).is_err());
        assert!(
            view.navigation_update(MAX_VIEW_JSON_BYTES + 1, json!({"pending":true}))
                .is_err()
        );

        // 视图和补齐消息各自没有超限，合并后仍需检查总长度。
        let long = "x".repeat(MAX_VIEW_JSON_BYTES / 2);
        let mut large = payload;
        large["view"]["title_i18n"] = json!({"en":long});
        let BrowseStep::View(view) = parse(large).unwrap() else {
            panic!("应保留目录视图")
        };
        let update = json!({"items":[item,{"id":"b","title":"目录","title_i18n":{"en":long}}]});
        let len = update.to_string().len();
        assert!(len < MAX_VIEW_JSON_BYTES);
        assert!(view.navigation_update(len, update).is_err());
    }

    #[test]
    fn navigation_reuse_is_scoped_to_the_same_parent_path_and_batch_cursor() {
        let group = json!({"type":"navigation", "key":"folder","label":"目录","action":"pick",
                          "items":[{"id":"a","title":"A"},{"id":"b","title":"B"}],"value":"a"});
        let list = json!({"type":"navigation","key":"album","label":"相册","action":"open",
                         "items":[{"id":"x","title":"X"}],"value":"x","more":true});
        let initial = json!({"view":{"rev":1,"title":"资料","actions":[],"blocks":[group,list]}});
        let parse = |ok: serde_json::Value, previous: Option<&UiView>| {
            parse_browse_reply(
                ok.to_string().len(),
                ok,
                previous.map_or(0, |v| v.rev),
                UI_PROTOCOL_V2,
                previous,
            )
        };
        for (idx, field, value) in [
            (0, "more", json!(false)),
            (0, "reuse", json!(true)),
            (1, "more", json!(null)),
            (1, "reuse", json!(null)),
            (1, "loaded_bytes", json!(1)),
        ] {
            let mut bad = initial.clone();
            bad["view"]["blocks"][idx][field] = value;
            assert!(parse(bad, None).is_err(), "{field}");
        }
        let BrowseStep::View(view) = parse(initial.clone(), None).unwrap() else {
            panic!("应打开列表")
        };
        let append = |ok: serde_json::Value| view.append_batch(1, ok.to_string().len(), ok);
        for invalid in [
            json!([[], false]),
            json!({"items":[],"more":true}),
            json!({"items":[{"id":"x","title":"重复"}],"more":false}),
            json!({"items":[{"id":"y","title":"1"},{"id":"y","title":"2"}],"more":false}),
            json!({"items":[],"more":false,"entries":[]}),
            json!({"items":[{"id":"y","title":"1","avatar_jpeg":"invalid"}],"more":true}),
            json!({"items":[]}),
            json!({"items":[],"more":null}),
        ] {
            assert!(append(invalid.clone()).is_err(), "{invalid}");
        }
        let mut reuse = initial.clone();
        reuse["view"]["blocks"][1]["items"] = json!([]);
        reuse["view"]["blocks"][1]["reuse"] = json!(true);
        assert!(parse(reuse.clone(), None).is_err());
        reuse["view"]["rev"] = json!(2);
        assert!(parse(reuse.clone(), Some(&view)).is_ok());
        for (path, value) in [
            ("/view/blocks/0/value", json!("b")),
            ("/view/blocks/0/key", json!("other")),
            ("/view/blocks/1/action", json!("different")),
            ("/view/blocks/1/key", json!("another")),
            ("/view/blocks/1/value", json!("missing")),
            ("/view/blocks/1/more", json!(false)),
            ("/view/blocks/1/items", json!([{"id":"x","title":"X"}])),
        ] {
            let mut bad = reuse.clone();
            *bad.pointer_mut(path).unwrap() = value;
            assert!(parse(bad, Some(&view)).is_err(), "{path}");
        }
        let oversized = (0..=MAX_CHOICE_ITEMS)
            .map(|i| json!({"id":i.to_string(),"title":"A"}))
            .collect::<Vec<_>>();
        assert!(append(json!({"items":oversized,"more":false})).is_err());
        assert!(
            view.append_batch(1, MAX_VIEW_JSON_BYTES + 1, json!({"items":[],"more":false}))
                .is_err()
        );
    }

    #[test]
    fn avatars_require_browse_v2_and_bounded_jpeg_data() {
        use base64::engine::general_purpose::STANDARD;
        let jpeg = |width, height| {
            let mut data = Vec::new();
            image::codecs::jpeg::JpegEncoder::new(&mut data)
                .encode_image(&image::RgbImage::new(width, height))
                .unwrap();
            STANDARD.encode(data)
        };
        let view = |avatar| {
            json!({"view": {
                "rev":1, "title":"项目",
                "blocks":[{
                    "type":"list", "key":"items", "label":"项目", "value":"a",
                    "items":[{"id":"a", "title":"A", "avatar_jpeg":avatar}]
                }],
                "actions":[{"id":"open", "label":"打开", "send":["items"]}]
            }})
        };
        let mut damaged = vec![0; MAX_AVATAR_BYTES];
        damaged[..3].copy_from_slice(&[0xff, 0xd8, 0xff]);
        damaged[MAX_AVATAR_BYTES - 2..].copy_from_slice(&[0xff, 0xd9]);
        let broken = view(json!(STANDARD.encode(damaged)));
        let BrowseStep::View(page) =
            parse_browse_step_for_ui(broken.to_string().len(), broken, 0, UI_PROTOCOL_V2).unwrap()
        else {
            panic!("应保留列表")
        };
        let UiBlock::List { items, .. } = &page.blocks[0] else {
            panic!("应保留列表条目")
        };
        assert!(matches!(
            items[0].avatar_rgba(),
            Err(AvatarError::Damaged(_))
        ));
        assert!(page.prepare_submission("open", &BTreeMap::new()).is_ok());

        let valid = view(json!(jpeg(256, 256)));
        let len = valid.to_string().len();
        assert!(parse_browse_step_for_ui(len, valid.clone(), 0, UI_PROTOCOL_V2).is_ok());
        assert!(parse_browse_step(len, valid.clone(), 0).is_err());
        assert!(parse_login_step(len, valid.clone(), 0, false).is_err());
        assert!(
            parse_browse_step_for_ui(MAX_VIEW_JSON_BYTES + 1, valid, 0, UI_PROTOCOL_V2).is_err()
        );
        for avatar in [
            json!(null),
            json!("https://example.test/photo.jpg"),
            json!(STANDARD.encode(b"not a jpeg")),
            json!(STANDARD.encode(vec![0; MAX_AVATAR_BYTES + 1])),
            json!(jpeg(257, 1)),
            json!(jpeg(1, 257)),
        ] {
            let invalid = view(avatar);
            assert!(
                parse_browse_step_for_ui(invalid.to_string().len(), invalid, 0, UI_PROTOCOL_V2)
                    .is_err()
            );
        }
    }

    #[test]
    fn browse_step_forbids_auth_controls_empty_entries_and_non_http_urls() {
        let qr_in_browse = json!({
            "view": {
                "rev": 1,
                "title": "越权",
                "blocks": [{ "type": "qr", "payload": "https://login.example/qr", "expires_in": 60, "poll_ms": 2000 }],
                "actions": []
            }
        });
        assert!(parse_browse_step(200, qr_in_browse, 0).is_err());

        let pwd_in_browse = json!({
            "view": {
                "rev": 1,
                "title": "越权",
                "blocks": [{
                    "type": "form",
                    "fields": [{ "type": "password", "key": "token", "label": "令牌" }]
                }],
                "actions": [{ "id": "go", "label": "继续", "send": ["token"] }]
            }
        });
        assert!(parse_browse_step(200, pwd_in_browse, 0).is_err());

        // 空 entries 与 file:// 地址一律拒绝
        assert!(parse_browse_step(32, json!({ "entries": [] }), 1).is_err());
        assert!(
            parse_browse_step(
                80,
                json!({ "entries": [{ "url": "file:///etc/passwd" }] }),
                1
            )
            .is_err()
        );

        let ok_entries = json!({
            "entries": [
                { "id": "c1-1", "title": "演示", "duration": 120.5, "size": 1048576, "url": "https://example.test/v/1" }
            ]
        });
        let BrowseStep::Entries(items) = parse_browse_step(150, ok_entries, 1).unwrap() else {
            panic!("应解析为 Entries");
        };
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].size, Some(1_048_576));
    }

    #[test]
    fn qr_poll_ms_clamps_to_minimum_one_second() {
        let view_ok = json!({
            "view": {
                "rev": 1,
                "title": "扫码登录",
                "blocks": [{
                    "type": "qr",
                    "payload": "tg://login?token=demo123456",
                    "expires_in": 60,
                    "poll_ms": 200
                }],
                "actions": []
            }
        });
        let LoginStep::View(view) = parse_login_step(200, view_ok, 0, false).unwrap() else {
            panic!("应解析为 View");
        };
        let (_, expires, poll_ms, _, _) = view.qr_block().unwrap();
        assert_eq!(expires, 60);
        assert_eq!(poll_ms, MIN_QR_POLL_MS);
    }
}
