//! 协议 2 原生插件界面模型（`ui.version = 1`）、账号元信息、确定性账号目录键与严格白名单校验。

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use url::Url;

use crate::manifest::{Op, Translations};
use crate::protocol::Entry;

/// 单次 `view` JSON 响应行的最大允许字节数（256 KiB）。
pub const MAX_VIEW_JSON_BYTES: usize = 256 * 1024;
/// 单个 `view` 允许的最大块数。
pub const MAX_VIEW_BLOCKS: usize = 16;
/// 单个 `view` 跨所有 `form` 与 `list` 块允许的最大输入项总数。
pub const MAX_VIEW_INPUTS: usize = 32;
/// 单个 `enum` 或 `list` 允许的最大候选项数。
pub const MAX_CHOICE_ITEMS: usize = 100;
/// 单个 `view` 允许的最大行动按钮数。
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
/// `list.items[].id` 允许的最大字节长度。
const MAX_LIST_ITEM_ID_LEN: usize = 128;
/// 单行标题或标签的最大字节长度。
const MAX_LABEL_LEN: usize = 256;
/// `note.text` 的最大字节长度。
const MAX_NOTE_LEN: usize = 4096;
/// 普通文本输入初值的最大字节长度。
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

fn validate_multiline_note(text: &str, what: &str, max_len: usize) -> Result<(), String> {
    if text.trim().is_empty() {
        return Err(format!("{what} 不能为空"));
    }
    if text.len() > max_len {
        return Err(format!("{what} 超过最大长度 {max_len} 字节"));
    }
    if text.chars().any(|c| c != '\n' && c.is_control()) {
        return Err(format!("{what} 不能包含除 \\n 外的控制字符"));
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

/// `list` 单选列表块中的一行条目。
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
}

/// 声明式界面视图中的一个内容块（白名单共 4 类）。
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
        items: Vec<UiListItem>,
        value: String,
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

/// 视图底部的行动按钮定义。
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
        items: &'a [UiListItem],
        default_value: &'a str,
    },
}

impl UiView {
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

    /// 按协议 `ui.version = 1` 的全部白名单、操作类型边界、数量/字节上限与引用闭合规则校验视图。
    pub fn validate(&self, op: Op, prev_rev: u32) -> Result<(), String> {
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
        let mut total_inputs = 0usize;

        for block in &self.blocks {
            match block {
                UiBlock::Note { text, .. } => {
                    validate_multiline_note(text, "note.text", MAX_NOTE_LEN)?;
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
                    total_inputs += fields.len();
                    if total_inputs > MAX_VIEW_INPUTS {
                        return Err(format!("单个 view 输入项总数不能超过 {MAX_VIEW_INPUTS}"));
                    }
                    for field in fields {
                        if op == Op::Browse && field.is_secret() {
                            return Err("browse 会话禁止使用 otp 或 password 控件".to_owned());
                        }
                        let key = field.key();
                        validate_ui_key(key, "form.fields[].key")?;
                        if !input_keys.insert(key.to_owned()) {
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
                                ..
                            } => {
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
                    key,
                    label,
                    items,
                    value,
                    ..
                } => {
                    total_inputs += 1;
                    if total_inputs > MAX_VIEW_INPUTS {
                        return Err(format!("单个 view 输入项总数不能超过 {MAX_VIEW_INPUTS}"));
                    }
                    validate_ui_key(key, "list.key")?;
                    if !input_keys.insert(key.clone()) {
                        return Err(format!("view 输入项 key 重复：{key}"));
                    }
                    validate_single_line(label, "list.label", false, MAX_LABEL_LEN)?;
                    if items.is_empty() || items.len() > MAX_CHOICE_ITEMS {
                        return Err(format!("list.items 数量须在 1..={MAX_CHOICE_ITEMS} 之间"));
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
                        validate_single_line(
                            &item.title,
                            "list.items[].title",
                            false,
                            MAX_LABEL_LEN,
                        )?;
                        if let Some(detail) = &item.detail {
                            validate_single_line(
                                detail,
                                "list.items[].detail",
                                false,
                                MAX_LABEL_LEN,
                            )?;
                        }
                        if !item_ids.insert(item.id.as_str()) {
                            return Err(format!("list ({key}) 条目 id 重复：{}", item.id));
                        }
                    }
                    if !item_ids.contains(value.as_str()) {
                        return Err(format!("list ({key}) 初值 {value:?} 不在 items 中"));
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
        if qr_count == 0 && self.actions.is_empty() {
            return Err("不含 qr 块的 view 必须至少声明 1 个 action".to_owned());
        }
        let mut action_ids = BTreeSet::new();
        for action in &self.actions {
            validate_ui_key(&action.id, "actions[].id")?;
            if !action_ids.insert(action.id.as_str()) {
                return Err(format!("actions 中 id 重复：{}", action.id));
            }
            validate_single_line(&action.label, "actions[].label", false, MAX_LABEL_LEN)?;
            let mut seen_send = BTreeSet::new();
            for k in &action.send {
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

    /// 校验点击行动 `action_id` 时的用户输入，并按 `action.send` 裁剪出严格匹配目标键集合的 `values` 映射。
    ///
    /// 特别契约：`password` 字段的必填判断仅检查 `!value.is_empty()`，绝不调用 `.trim()` 剥离首尾空格。
    pub fn prepare_submission(
        &self,
        action_id: &str,
        raw_inputs: &BTreeMap<String, serde_json::Value>,
    ) -> Result<BTreeMap<String, serde_json::Value>, UiSubmitError> {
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
                UiBlock::Note { .. } | UiBlock::Qr { .. } => {}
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
                    if text.chars().any(char::is_control) {
                        return Err(UiSubmitError {
                            field_key: Some(key.to_owned()),
                            message: format!("字段 {key} 不能包含控制字符"),
                        });
                    }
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

/// 解析并校验 `login` 单步 `ok` 载荷（含 256 KiB 原始字节上限与 `rev == prev_rev + 1` 严格递增校验）。
pub fn parse_login_step(
    raw_bytes_len: usize,
    ok: serde_json::Value,
    prev_rev: u32,
    is_poll: bool,
) -> Result<LoginStep, String> {
    if raw_bytes_len > MAX_VIEW_JSON_BYTES {
        return Err(format!(
            "login 响应超出 {MAX_VIEW_JSON_BYTES} 字节上限（实际 {raw_bytes_len} 字节）"
        ));
    }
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
    if raw_bytes_len > MAX_VIEW_JSON_BYTES {
        return Err(format!(
            "browse 响应超出 {MAX_VIEW_JSON_BYTES} 字节上限（实际 {raw_bytes_len} 字节）"
        ));
    }
    let parsed: RawBrowseOk = serde_json::from_value(ok)
        .map_err(|err| format!("browse 的 ok 载荷结构不符合白名单：{err}"))?;
    match (parsed.view, parsed.entries) {
        (Some(view), None) => {
            view.validate(Op::Browse, prev_rev)?;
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
