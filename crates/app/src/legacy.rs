//! 0.5.x 的旧数据（应用里唯一提到 yt-dlp 的地方，连同存储第 13 版的迁移）：0.5.x 把 yt-dlp 与它的依赖装在任务存储旁的
//! 组件目录里，用户装它时同意过。存储的迁移看不到文件，记下一条 `legacy` 状态的 `yt-dlp`；服务启动时照组件目录定下它。

use std::path::Path;

use rusqlite::Transaction;
use serde::Deserialize;

use crate::Error;
use crate::store::{self, RowState};

/// 0.5.x 装的那个插件的编号。
const PLUGIN: &str = "yt-dlp";

/// 0.5.x 的组件目录里 `state.json` 用到的那一项。
#[derive(Deserialize)]
struct State {
    /// 在用的 yt-dlp 的版本
    yt_dlp: String,
}

/// 照 0.5.x 的组件目录 `components`（没有时为 None）定下 `legacy` 状态的那一条：那里装着 yt-dlp（`state.json` 记着
/// 版本）时改为待安装、返回 true，调用方随后删掉旧目录（运行时由应用重新解出）、从默认仓库装它；没装过时删掉这一条。
/// 没有这一条时什么也不做，返回 false。
pub(crate) fn settle(tx: &Transaction<'_>, components: Option<&Path>) -> Result<bool, Error> {
    let Some(mut row) = store::plugins(tx)?
        .into_iter()
        .find(|row| row.id == PLUGIN && row.state == RowState::Legacy)
    else {
        return Ok(false);
    };
    let installed = components.is_some_and(|dir| {
        std::fs::read(dir.join("state.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<State>(&bytes).ok())
            .is_some_and(|state| !state.yt_dlp.is_empty())
    });
    if !installed {
        store::delete_plugin(tx, PLUGIN)?;
        return Ok(false);
    }
    row.state = RowState::Pending;
    store::put_plugin(tx, &row)?;
    Ok(true)
}
