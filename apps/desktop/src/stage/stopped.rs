//! 停着：暂停、失败、放弃没做完。盘里写已有多少（失败写简写），读数按任务的种类写已有的内容与保存到；失败另写原因与怎么办。

use std::time::Duration;

use solen_app::web::Container;
use solen_app::{Failure, FailureKind, Kind, Status};
use solen_scene::Mode;

use super::{Around, Big, Note, Readout, Scene, Trouble, files, stats, steps};
use crate::tasks::{Amount, Disk, FileAmount, Row};
use crate::widgets::{Stat, Step};
use crate::{format, theme};

/// 识别点播时间段裁切与播放列表计划变更相关的结构化失败，生成友好的三语说明与调整重试引导。
/// 返回 `(圆盘短标题, 失败原因, 处理建议, 是否属于裁切区间调整)`。
pub(crate) fn clip_failure_guidance(
    failure: &Failure,
) -> Option<(&'static str, &'static str, String, bool)> {
    use solen_app::FailureDetail;
    match failure.detail.as_deref()? {
        FailureDetail::ClipBeyondEnd { duration_ms } => {
            let dur = format::clock_ms(*duration_ms);
            Some((
                tr!("起点越界", "起點越界", "Out of range"),
                tr!(
                    "截取起始时间超出视频总时长",
                    "截取起始時間超出影片總時長",
                    "Clip start time exceeds video duration"
                ),
                tr_format!(
                    "该视频实际总时长为 {dur}。点击下方「调整裁切并重试」可回到选轨界面修改起止时间。",
                    "該影片實際總時長為 {dur}。點擊下方「調整裁切並重試」可回到選軌介面修改起止時間。",
                    "Actual video duration is {dur}. Click Adjust clip & retry below to reopen track selection and update the time range."
                ),
                true,
            ))
        }
        FailureDetail::ClipLive => Some((
            tr!("直播流", "直播串流", "Live stream"),
            tr!(
                "直播流不支持按固定时间段裁切",
                "直播串流不支援按固定時間段裁切",
                "Live streams cannot be clipped by timestamp"
            ),
            tr!(
                "该地址当前为实时直播流。点击下方「重新配置并下载」可回到选轨界面关闭时间段裁切并录制直播。",
                "該位址目前為即時直播串流。點擊下方「重新配置並下載」可回到選軌介面關閉時間段裁切並錄製直播。",
                "This URL is currently a live stream. Click Reconfigure & retry below to reopen track selection without clipping."
            )
            .to_owned(),
            false,
        )),
        FailureDetail::WorkDirPlanChanged => Some((
            tr!("区间变更", "區間變更", "Plan changed"),
            tr!(
                "播放列表分片或裁切区间已变化，无法沿用旧缓存续传",
                "播放清單分片或裁切區間已變化，無法沿用舊快取續傳",
                "Playlist segments or clip range changed; existing cache cannot resume"
            ),
            tr!(
                "为确保关键帧与音画时间轴严格对齐，请点击下方「重新配置并下载」建立干净的新下载任务。",
                "為確保關鍵影格與音畫時間軸嚴格對齊，請點擊下方「重新配置並下載」建立乾淨的新下載任務。",
                "To keep keyframes, audio, and video strictly aligned, click Reconfigure & retry below to start a clean task."
            )
            .to_owned(),
            false,
        )),
        _ => None,
    }
}

/// 判断该失败是否源于 Windows 缺少 Microsoft Edge WebView2 运行时。
pub(super) fn is_webview2_missing(failure: &Failure) -> bool {
    failure
        .message
        .contains(solen_webview::WEBVIEW2_DOWNLOAD_URL)
}

pub(super) fn scene(row: &Row, around: &Around<'_>) -> Scene {
    let kept = kept(row);
    let line = match &row.task.spec.kind {
        Kind::Pending(_) => String::new(),
        _ => kept.line,
    };
    let state = |text: &'static str| {
        if row.resuming {
            tr!("正在继续", "正在繼續", "Resuming")
        } else if row.replacing_source {
            tr!("正在核对", "正在核對", "Verifying")
        } else {
            text
        }
    };
    let share = kept.share.unwrap_or(0.);
    let source_recovery = super::can_replace_source(row);
    let mut notes = kept.note.map(Note::warn).into_iter().collect::<Vec<_>>();
    let (readout, mode, step, trouble) = match &row.task.status {
        Status::Failed(failure) if source_recovery => (
            Readout {
                state: state(tr!("需要处理", "需要處理", "Needs attention")).into(),
                tone: theme::warn(),
                big: Big::Phrase(if failure.kind == FailureKind::Status(403) {
                    "403".to_owned()
                } else if failure.kind == FailureKind::SourceChanged {
                    tr!("内容不符", "內容不符", "Mismatch").to_owned()
                } else {
                    tr!("地址过期", "位址過期", "Link expired").to_owned()
                }),
                line: kept_line(row, &line),
            },
            Mode::Failed {
                progress: kept.share.filter(|share| *share > 0.),
            },
            Step::Stopped,
            row.unconfirmed_source.is_none().then(|| {
                if failure.kind == FailureKind::Status(403) {
                    trouble(row, failure, format::failure(failure.kind), around)
                } else {
                    source_trouble(row, around)
                }
            }),
        ),
        Status::Failed(failure) if is_webview2_missing(failure) => (
            Readout {
                state: state(tr!("需要处理", "需要處理", "Needs attention")).into(),
                tone: theme::warn(),
                big: Big::Phrase("WebView2".to_owned()),
                line,
            },
            Mode::Failed {
                progress: kept.share.filter(|share| *share > 0.),
            },
            Step::Stopped,
            Some(Trouble {
                reason: tr!(
                    "缺少 Microsoft Edge WebView2 运行时",
                    "缺少 Microsoft Edge WebView2 執行階段",
                    "Microsoft Edge WebView2 Runtime is required"
                ),
                advice: tr!(
                    "当前系统未安装 WebView2 运行时，无法打开内置网页。请点击下方按钮前往微软官方页面安装常青版运行库（Evergreen Bootstrapper），安装完成后点击「重试」。",
                    "目前系統未安裝 WebView2 執行階段，無法開啟內建網頁。請點擊下方按鈕前往微軟官方頁面安裝常青版執行階段（Evergreen Bootstrapper），安裝完成後點擊「重試」。",
                    "The built-in browser requires Microsoft Edge WebView2 Runtime. Download and install the Evergreen Bootstrapper from Microsoft below, then retry."
                )
                .to_owned(),
                warning: None,
                plugin: None,
            }),
        ),
        Status::Failed(failure) if solen_app::live_offline_state(failure).is_some() => {
            let offline = solen_app::live_offline_state(failure).expect("已由分支守卫确认");
            let has_recorded = Amount::of(row).is_some_and(|amount| amount.done > 0);
            let (short, reason, advice) = match offline {
                solen_app::LiveOfflineState::Upcoming => (
                    tr!("尚未开播", "尚未開播", "Upcoming"),
                    tr!("这场直播尚未开始", "這場直播尚未開始", "This live stream has not started yet"),
                    tr!(
                        "开播后点击「重试」即可开始录制",
                        "開播後點擊「重試」即可開始錄製",
                        "Click Retry once the live stream starts."
                    ),
                ),
                solen_app::LiveOfflineState::Offline => (
                    tr!("未开播", "未開播", "Offline"),
                    tr!(
                        "主播当前未开播或直播已结束",
                        "主播目前未開播或直播已結束",
                        "The channel is offline or the live stream has ended"
                    ),
                    if has_recorded {
                        tr!(
                            "可以写出已录的内容，或在开播后点击「重试」重新获取直播流",
                            "可以輸出已錄的內容，或在開播後點擊「重試」重新取得直播串流",
                            "Save the recording so far, or retry once the channel goes live again."
                        )
                    } else {
                        tr!(
                            "开播后点击「重试」即可开始录制",
                            "開播後點擊「重試」即可開始錄製",
                            "Click Retry once the channel goes live."
                        )
                    },
                ),
            };
            (
                Readout {
                    state: state(tr!("未开播", "未開播", "Offline")).into(),
                    tone: theme::ink_2(),
                    big: Big::Phrase(short.to_owned()),
                    line,
                },
                Mode::Failed {
                    progress: kept.share.filter(|share| *share > 0.),
                },
                Step::Stopped,
                Some(Trouble {
                    reason,
                    advice: advice.to_owned(),
                    warning: None,
                    plugin: None,
                }),
            )
        }
        Status::Failed(failure) if clip_failure_guidance(failure).is_some() => {
            let (short, reason, advice, _) =
                clip_failure_guidance(failure).expect("已由分支守卫确认");
            (
                Readout {
                    state: state(tr!("需要处理", "需要處理", "Needs attention")).into(),
                    tone: theme::warn(),
                    big: Big::Phrase(short.to_owned()),
                    line,
                },
                Mode::Failed {
                    progress: kept.share.filter(|share| *share > 0.),
                },
                Step::Stopped,
                Some(Trouble {
                    reason,
                    advice,
                    warning: None,
                    plugin: None,
                }),
            )
        }
        Status::Failed(failure) => {
            let text = format::failure(failure.kind);
            let line = if line.is_empty() && failure.kind == FailureKind::WebCookiesDenied {
                tr!("尚未开始下载", "尚未開始下載", "Download has not started").to_owned()
            } else {
                line
            };
            (
                Readout {
                    state: state(tr!("需要处理", "需要處理", "Needs attention")).into(),
                    tone: theme::warn(),
                    big: Big::Phrase(text.short.clone()),
                    line,
                },
                Mode::Failed {
                    progress: kept.share.filter(|share| *share > 0.),
                },
                Step::Stopped,
                Some(trouble(row, failure, text, around)),
            )
        }
        Status::DiscardUnfinished => {
            notes.push(Note::warn(tr!(
                "部分文件没有删除，原因见提示。处理后再放弃一次",
                "部分檔案沒有刪除，原因見提示。處理後再放棄一次",
                "Some files remain. Check the notice, resolve the issue and discard again."
            )));
            (
                Readout {
                    state: tr!("需要处理", "需要處理", "Needs attention").into(),
                    tone: theme::warn(),
                    big: Big::Phrase(
                        tr!("放弃未完成", "放棄未完成", "Discard incomplete").to_owned(),
                    ),
                    line: String::new(),
                },
                Mode::Failed { progress: None },
                Step::Stopped,
                None,
            )
        }
        _ => {
            let state_label = if let Some(ts) = row.task.scheduled_at {
                let at = crate::clock::local(ts, "%H:%M").unwrap_or_else(|| "--:--".to_owned());
                tr_format!("已定时 · {at}", "已定時 · {at}", "Scheduled · {at}")
            } else {
                state(tr!("已暂停", "已暫停", "Paused")).to_owned()
            };
            (
                Readout {
                    state: state_label.into(),
                    tone: theme::ink_2(),
                    big: kept.big,
                    line,
                },
                Mode::Paused { progress: share },
                Step::Paused,
                None,
            )
        }
    };
    let cells = if row.task.status == Status::DiscardUnfinished
        || (source_recovery && row.unconfirmed_source.is_some())
    {
        Vec::new()
    } else {
        let mut cells = kept.cells;
        cells.push(stats::saved_to(row, around));
        cells
    };
    Scene {
        stats: cells,
        notes,
        trouble,
        files: files::lines(row),
        source_recovery,
        ..Scene::new(readout, mode, steps::halted(row, step))
    }
}

fn kept_line(row: &Row, fallback: &str) -> String {
    if let Some(amount) = FileAmount::of(row).filter(|amount| amount.bytes > 0) {
        let done = format::bytes(amount.bytes);
        return match amount.total {
            Some(total) => {
                let total = format::bytes(total);
                tr_format!(
                    "已下 {done} / {total} · 都保留着",
                    "已下 {done} / {total} · 都保留著",
                    "Kept {done} / {total}"
                )
            }
            None => tr_format!(
                "已下 {done} · 都保留着",
                "已下 {done} · 都保留著",
                "Kept {done}"
            ),
        };
    }
    if let Some(amount) = Amount::of(row).filter(|amount| amount.done > 0) {
        let done = format::bytes(amount.bytes);
        return tr_format!(
            "已下 {done} · 都保留着",
            "已下 {done} · 都保留著",
            "Kept {done}"
        );
    }
    fallback.to_owned()
}

fn source_trouble(row: &Row, around: &Around<'_>) -> Trouble {
    let advice = if row.task.spec.openable_source_page().is_some()
        || around.replaceable_plugin.is_some()
    {
        tr!(
            "从原来源重新获取，或粘贴新的下载链接 / curl 命令；核对是同一份内容后从已下载处接着下",
            "從原來源重新取得，或貼上新的下載連結 / curl 指令；核對是同一份內容後從已下載處接著下",
            "Refresh from the source or paste a new link or cURL command to verify and resume."
        )
    } else {
        tr!(
            "粘贴新的下载链接或 curl 命令；核对是同一个文件后从已下载处接着下",
            "貼上新的下載連結或 curl 指令；核對是同一個檔案後從已下載處接著下",
            "Paste a new download link or cURL command. Solen will verify and resume where it stopped."
        )
    };
    Trouble {
        reason: if solen_app::is_expired_download(&row.task) {
            tr!("下载地址已过期", "下載位址已過期", "Download link expired")
        } else {
            tr!(
                "文件内容与已下载部分不符",
                "檔案內容與已下載部分不符",
                "The file differs from the downloaded data"
            )
        },
        advice: advice.to_owned(),
        warning: None,
        plugin: None,
    }
}

/// 失败的原因与怎么办；这一种失败没有通用的办法时写错误原文。
fn trouble(
    row: &Row,
    failure: &Failure,
    text: format::FailureText,
    around: &Around<'_>,
) -> Trouble {
    let advice = match (&row.task.spec.kind, failure.kind) {
        (Kind::Hls(hls), FailureKind::Mp4Unsupported) if hls.audio_only => Some(tr!(
            "该音轨编码无法写入 M4A，请放弃或改选其他音轨",
            "該音軌編碼無法寫入 M4A，請放棄或改選其他音軌",
            "This audio codec cannot be saved as M4A. Discard the task or choose another track."
        )),
        (Kind::Web(web), FailureKind::Mp4Unsupported) => match web.container {
            Container::Original => Some(tr!(
                "放弃后重新粘贴网页，选择其他画质",
                "放棄後重新貼上網頁，選擇其他畫質",
                "Discard the task, paste the URL again and choose a different quality."
            )),
            Container::Mp4 if web.video.is_none() => Some(tr!(
                "可以改用 MKA，已下载的内容保留",
                "可以改用 MKA，已下載的內容保留",
                "Switch to MKA and keep your downloaded data."
            )),
            Container::Mp4 => Some(tr!(
                "可以改用 MKV，已下载的内容保留",
                "可以改用 MKV，已下載的內容保留",
                "Switch to MKV and keep your downloaded data."
            )),
            Container::Matroska => None,
        },
        (Kind::Web(_), FailureKind::WebLogin) => Some(tr!(
            "在网页中登录后自动继续；也可以把 Cookie 加入请求头，或在插件设置中选择已登录的浏览器",
            "在網頁中登入後自動繼續；也可以把 Cookie 加入請求標頭，或在外掛設定中選擇已登入的瀏覽器",
            "Sign in on the page to resume automatically. You can also add a Cookie header or select a signed-in browser in plugin settings."
        )),
        (Kind::Pending(_), FailureKind::WebLogin) => Some(tr!(
            "重试时会打开网页供登录；也可以把 Cookie 加入请求头，或在插件设置中选择已登录的浏览器",
            "重試時會開啟網頁供登入；也可以把 Cookie 加入請求標頭，或在外掛設定中選擇已登入的瀏覽器",
            "Retry to open the sign-in page. You can also add a Cookie header or select a signed-in browser in plugin settings."
        )),
        (Kind::Hls(hls), FailureKind::NothingToWrite)
            if hls.live && row.task.spec.openable_source_page().is_some() =>
        {
            Some(tr!(
                "尚未录到可合并的分片；点击「重试」将重新从来源页获取最新直播地址",
                "尚未錄到可合併的分片；點擊「重試」將重新從來源頁取得最新直播位址",
                "No mergeable segments were recorded yet. Retry to fetch a fresh live stream URL from the source page."
            ))
        }
        (Kind::Cloud(cloud), FailureKind::CloudLogin) if cloud.plugin.is_none() => Some(tr!(
            "内置云离线已迁出为独立插件，所有已下载分片与进度均已保留。在下方绑定已登录的云离线插件即可继续下载，或前往插件页安装云离线插件",
            "內建雲離線已遷出為獨立外掛，所有已下載分片與進度均已保留。在下方綁定已登入的雲離線外掛即可繼續下載，或前往外掛頁安裝雲離線外掛",
            "Built-in cloud offload moved to a standalone plugin. All downloaded shards and progress are preserved. Bind a signed-in cloud plugin below to resume, or open Plugins to install one."
        )),
        (Kind::Cloud(_), FailureKind::CloudLogin) if failure.message.contains("原离线文件") => {
            Some(tr!(
                "云端未找到该任务的原离线文件，可能绑定的云离线插件或账号与原任务不一致；本地已下载分片已完整保留，请核对绑定的插件与账号后重试",
                "雲端找不到該任務的原離線檔案，可能綁定的雲離線外掛或帳號與原任務不一致；本機已下載分片已完整保留，請核對綁定的外掛與帳號後重試",
                "The original cloud file was not found (the bound plugin or account may differ from the original task). Local downloaded shards are preserved; verify the plugin and account, then retry."
            ))
        }
        _ => text.advice,
    };
    let macos_cookies_denied =
        cfg!(target_os = "macos") && failure.kind == FailureKind::WebCookiesDenied;
    let plugin = if macos_cookies_denied {
        // macOS 失败页 D3 已将「打开插件设置」纳入底部操作栏 / 「更多」菜单
        None
    } else {
        match (&row.task.spec.kind, failure.kind) {
            (Kind::Web(web), FailureKind::WebCookies(_) | FailureKind::WebCookiesDenied) => {
                Some((web.plugin.clone(), true))
            }
            (Kind::Web(web), FailureKind::WebLogin) if around.plugin_cookie_settings => {
                Some((web.plugin.clone(), true))
            }
            (Kind::Web(web), FailureKind::Plugin | FailureKind::WebExtract) => {
                Some((web.plugin.clone(), false))
            }
            _ => None,
        }
    };
    let warning = if macos_cookies_denied {
        let localized_fail = localized_failure_text(failure, crate::i18n::current());
        around
            .disk_access
            .recheck_denied
            .as_deref()
            .map(|reason| {
                let reason = if reason.is_empty() {
                    localized_fail.as_str()
                } else {
                    reason
                }
                .trim_end_matches(['.', '。']);
                if around.disk_access.needs_relaunch {
                    tr_format!(
                        "仍无法读取：{reason}。若已在系统设置中打开开关，需要重新打开 Solen 才能生效。",
                        "仍無法讀取：{reason}。若已在系統設定中開啟開關，需要重新開啟 Solen 才能生效。",
                        "Still denied: {reason}. If you turned on the switch in System Settings, reopen Solen for it to take effect."
                    )
                } else {
                    tr_format!(
                        "仍无法读取：{reason}",
                        "仍無法讀取：{reason}",
                        "Still denied: {reason}"
                    )
                }
            })
    } else {
        None
    };
    Trouble {
        reason: text.reason,
        advice: if macos_cookies_denied {
            tr!(
                "macOS 要求为 Solen 打开「完全磁盘访问权限」。授权对象是 Solen 整个应用，范围超出浏览器数据。",
                "macOS 要求為 Solen 開啟「完整磁碟存取權」。授權對象是 Solen 整個應用程式，範圍超出瀏覽器資料。",
                "macOS requires Full Disk Access for Solen. Permission applies to Solen as a whole and reaches beyond browser data."
            )
            .to_owned()
        } else {
            let localized = localized_failure_text(failure, crate::i18n::current());
            match failure.kind {
                FailureKind::WebCookies(Some(reason)) => cookie_help(reason, &localized),
                FailureKind::WebCookiesDenied => {
                    cookie_help(solen_app::plugin::CookieReason::Denied, &localized)
                }
                _ => advice.map_or(localized, str::to_owned),
            }
        },
        warning,
        plugin,
    }
}

fn contains_cjk(text: &str) -> bool {
    text.chars()
        .any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c) || ('\u{3400}'..='\u{4DBF}').contains(&c))
}

fn localized_failure_text(failure: &Failure, lang: solen_app::Language) -> String {
    if failure.detail.is_none() && !failure.message.trim().is_empty() {
        let mapped = crate::i18n::backend_text_for(&failure.message, lang);
        if !mapped.trim().is_empty()
            && (lang != solen_app::Language::English || !contains_cjk(&mapped))
        {
            return mapped;
        }
    }
    failure.text(lang)
}

fn cookie_help(reason: solen_app::plugin::CookieReason, raw: &str) -> String {
    use solen_app::plugin::CookieReason as R;
    let help = match reason {
        R::Missing => tr!(
            "未找到 Cookie，请确认已用所选浏览器打开过网站",
            "找不到 Cookie，請確認已使用所選瀏覽器開啟過網站",
            "No cookies found. Open the site in the selected browser."
        ),
        R::Denied if cfg!(target_os = "macos") => tr!(
            "系统未允许 Solen 读取浏览器数据，请检查「系统设置 → 隐私与安全性 → 完全磁盘访问权限」",
            "系統不允許 Solen 讀取瀏覽器資料，請檢查「系統設定 → 隱私權與安全性 → 完整磁碟存取權」",
            "Solen cannot read browser data. Check System Settings → Privacy & Security → Full Disk Access."
        ),
        R::Denied => tr!(
            "没有权限读取浏览器的数据目录",
            "沒有權限讀取瀏覽器的資料目錄",
            "Access to the browser data folder was denied."
        ),
        R::Keychain => tr!(
            "请在钥匙串提示中允许读取浏览器 Cookie 密钥后重试",
            "請在鑰匙圈提示中允許讀取瀏覽器 Cookie 密鑰後再試",
            "Allow access to the browser cookie key in Keychain and retry."
        ),
        R::Keyring => tr!(
            "无法从系统密钥环获取 Cookie 解密密钥",
            "無法從系統金鑰環取得 Cookie 解密金鑰",
            "Could not retrieve the cookie decryption key from the system keyring."
        ),
        R::Encrypted => tr!(
            "应用绑定加密限制了 Cookie 读取，请改用 Firefox 或在内置网页中登录",
            "應用程式繫結加密限制了 Cookie 讀取，請改用 Firefox 或透過內建網頁登入",
            "App-bound encryption prevents cookie access. Try Firefox or sign in using the built-in browser."
        ),
        R::Locked => tr!(
            "Cookie 数据库正被占用，请关闭浏览器后重试",
            "Cookie 資料庫使用中，請關閉瀏覽器後再試",
            "The cookie database is locked. Close the browser and retry."
        ),
        R::Stalled => tr!(
            "读取 Cookie 超时，请检查系统授权窗口或关闭浏览器后重试",
            "讀取 Cookie 逾時，請檢查系統授權視窗或關閉瀏覽器後再試",
            "Reading cookies timed out. Check for a permission prompt or close the browser and retry."
        ),
        R::Other => return raw.to_owned(),
    };
    if raw.is_empty() || raw == help {
        help.to_owned()
    } else {
        format!("{help} · {raw}")
    }
}

/// 停着的任务已有的内容。
struct Kept {
    /// 已有的比例（0 到 1）；不知道合计时为 None
    share: Option<f32>,
    big: Big,
    line: String,
    /// 要留意的：读不出、不能续传
    note: Option<String>,
    cells: Vec<Stat>,
}

impl Kept {
    /// 还没有内容，或不知道有多少：`line` 写为什么。
    fn nothing(line: &str) -> Kept {
        Kept {
            share: None,
            big: Big::none(),
            line: line.to_owned(),
            note: None,
            cells: Vec::new(),
        }
    }
}

/// 读数里停着的速度与剩余。暂停的非直播任务可在速度格预设单任务限速。
fn idle_cells(row: &Row) -> Vec<Stat> {
    let mut speed = Stat::new(tr!("速度", "速度", "Speed"), "—");
    if row.task.status == Status::Paused
        && !row.task.spec.is_live()
        && row.task.spec.pending().is_none()
    {
        speed = speed.speed_limit(row.task.speed_limit);
    }
    vec![speed, stats::left_time(None)]
}

fn kept(row: &Row) -> Kept {
    if let Disk::Unreadable(reason) = &row.disk {
        return Kept {
            note: Some(tr_format!(
                "无法读取已下载的内容：{reason}",
                "無法讀取已下載的內容：{reason}",
                "Could not read downloaded data. {reason}"
            )),
            ..Kept::nothing("")
        };
    }
    match &row.task.spec.kind {
        Kind::Pending(_) => Kept::nothing(""),
        Kind::Hls(_) => kept_hls(row),
        Kind::FlvLive(_) => {
            let segs = &row.task.flv_segments;
            if segs.is_empty() {
                Kept::nothing(tr!(
                    "尚未保存完整分段",
                    "尚未儲存完整分段",
                    "No completed segments yet"
                ))
            } else {
                let count = segs.len();
                let dur = format::clock(std::time::Duration::from_millis(
                    segs.iter()
                        .map(|s| s.duration_ms)
                        .fold(0, u64::saturating_add),
                ));
                let size = format::bytes(segs.iter().map(|s| s.bytes).fold(0, u64::saturating_add));
                let text = tr_format!(
                    "已安全保存 {count} 段 · {dur} · {size}",
                    "已安全儲存 {count} 段 · {dur} · {size}",
                    "{count} segments saved · {dur} · {size}"
                );
                Kept::nothing(&text)
            }
        }
        Kind::File(_) if !row.resumable() => Kept {
            note: Some(
                tr!(
                    "服务器不支持续传，继续时从头下载",
                    "伺服器不支援續傳，繼續時從頭下載",
                    "The server cannot resume. Continuing restarts the download."
                )
                .to_owned(),
            ),
            ..Kept::nothing("")
        },
        Kind::Torrent(_) if matches!(&row.disk, Disk::Torrent(saved) if !saved.trusted) => {
            Kept::nothing(tr!(
                "继续时重新校验",
                "繼續時重新驗證",
                "Files will be verified on resume"
            ))
        }
        Kind::Cloud(cloud) if matches!(&row.disk, Disk::Cloud(files) if files.is_empty()) => {
            Kept::nothing(if cloud.job.is_some() {
                tr!(
                    "云端离线尚未完成",
                    "雲端離線尚未完成",
                    "Cloud download incomplete"
                )
            } else {
                tr!(
                    "尚未提交到云端离线",
                    "尚未提交到雲端離線",
                    "Not yet submitted to cloud"
                )
            })
        }
        Kind::File(_) | Kind::Torrent(_) | Kind::Cloud(_) | Kind::Web(_) => kept_bytes(row),
    }
}

/// 按字节算的任务：文件、BT、云离线、网页视频。
fn kept_bytes(row: &Row) -> Kept {
    let Some(amount) = FileAmount::of(row).filter(|amount| amount.bytes > 0) else {
        return Kept::nothing(match row.disk {
            Disk::Unread => tr!("正在读取", "正在讀取", "Reading"),
            _ => tr!("还没有下载内容", "還沒有下載內容", "Nothing downloaded yet"),
        });
    };
    let share = amount.fraction();
    Kept {
        share,
        big: share.map_or_else(|| Big::bytes(amount.bytes), Big::percent),
        line: match amount.total {
            Some(total) => format!("{} / {}", format::bytes(amount.bytes), format::bytes(total)),
            None => tr!("已下载", "已下載", "Downloaded").to_owned(),
        },
        note: None,
        cells: idle_cells(row),
    }
}

fn kept_hls(row: &Row) -> Kept {
    let Some(amount) = Amount::of(row).filter(|amount| amount.done > 0) else {
        return Kept::nothing(match row.disk {
            Disk::Unread => tr!("正在读取", "正在讀取", "Reading"),
            // 存储里记着总片数说明下过；macOS 上外接盘卸下与目录被删分不出来
            Disk::Read(None) if row.task.total.is_some() => {
                tr!(
                    "找不到任务目录，磁盘未连接或目录已删除",
                    "找不到任務目錄，磁碟未連接或目錄已刪除",
                    "Task folder missing. The drive may be disconnected or the folder deleted."
                )
            }
            _ => tr!("还没有下载内容", "還沒有下載內容", "Nothing downloaded yet"),
        });
    };
    let (done, size) = (amount.done, format::bytes(amount.bytes));
    if row.recording() || row.task.write_only {
        return Kept {
            share: None,
            big: time(amount.duration),
            line: tr_format!("已录 · {size}", "已錄 · {size}", "Recorded · {size}"),
            note: None,
            cells: vec![
                stats::bytes(tr!("大小", "大小", "Size"), amount.bytes),
                stats::count(tr!("分片", "分片", "Segment"), done, None),
            ],
        };
    }
    let total = (amount.total > 0).then_some(amount.total);
    let mut cells = idle_cells(row);
    cells.push(stats::count(tr!("分片", "分片", "Segment"), done, total));
    Kept {
        share: total.map(|_| amount.fraction()),
        big: if total.is_some() {
            Big::percent(amount.fraction())
        } else {
            Big::bytes(amount.bytes)
        },
        line: match total {
            Some(total) => tr_format!(
                "{done} / {total} 片 · {size}",
                "{done} / {total} 片 · {size}",
                "Segments · {done} / {total} · {size}"
            ),
            None => tr_format!(
                "已下载 {done} 片",
                "已下載 {done} 片",
                "Segments downloaded · {done}"
            ),
        },
        note: None,
        cells,
    }
}

/// 盘里的时长。
pub(super) fn time(duration: Duration) -> Big {
    Big::Figure {
        number: format::clock(duration),
        unit: None,
    }
}

#[cfg(test)]
mod tests {
    use hs_m3u8_core::Progress;

    use super::*;
    use crate::stage::testing::{around, number};
    use crate::tasks::sample::{row, saved};

    /// 暂停的任务按任务目录里读到的与存储里的总片数写；读之前、读不出、目录不在各有说法。
    #[test]
    fn paused_tasks_show_what_is_in_the_work_dir() {
        let mut paused = row(Status::Paused, false, Some(160));
        assert_eq!(scene(&paused, &around()).readout.line, "正在读取");
        paused.disk = Disk::Unreadable("权限不够".into());
        assert!(
            scene(&paused, &around()).notes[0]
                .text
                .ends_with("权限不够")
        );
        paused.disk = Disk::Read(None);
        let gone = scene(&paused, &around());
        assert!(gone.readout.line.starts_with("找不到任务目录"));
        paused.disk = Disk::Read(Some(saved(40, false)));
        let seen = scene(&paused, &around());
        assert_eq!(number(&seen), "25");
        assert_eq!(seen.mode, Mode::Paused { progress: 0.25 });
        assert_eq!(seen.readout.line, "40 / 160 片 · 4.0 MB");
        assert_eq!(seen.steps[1], ("下载 · 已暂停".into(), Step::Paused));
        paused.task.total = None;
        assert_eq!(scene(&paused, &around()).readout.line, "已下载 40 片");
    }

    /// 继续后遇到 403 进入过期恢复态（稿 R2）：这次运行的进度是 0/0，读到任务目录后按目录里保留的内容写；
    /// 非过期的普通失败（如 500）仍写原始状态码与分片读数。
    #[test]
    fn a_resume_that_fails_early_still_shows_the_work_dir() {
        let forbidden = Failure {
            kind: FailureKind::Status(403),
            message: "HTTP 状态 403".into(),
            detail: None,
        };
        let mut expired = row(Status::Failed(forbidden), false, Some(420));
        expired.progress = Some(Progress::default());
        expired.disk = Disk::Read(Some(saved(105, false)));
        let seen = scene(&expired, &around());
        assert!(seen.source_recovery);
        assert_eq!(
            seen.mode,
            Mode::Failed {
                progress: Some(0.25)
            }
        );
        assert!(matches!(&seen.readout.big, Big::Phrase(text) if text == "403"));
        assert_eq!(seen.readout.line, "已下 4.0 MB · 都保留着");
        assert_eq!(seen.trouble.unwrap().reason, "服务器拒绝了请求");

        let server_err = Failure {
            kind: FailureKind::Status(500),
            message: "HTTP 状态 500".into(),
            detail: None,
        };
        let mut failed = row(Status::Failed(server_err), false, Some(420));
        failed.progress = Some(Progress::default());
        failed.disk = Disk::Read(Some(saved(105, false)));
        let seen_500 = scene(&failed, &around());
        assert!(!seen_500.source_recovery);
        assert!(matches!(&seen_500.readout.big, Big::Phrase(text) if text == "500"));
        assert_eq!(seen_500.readout.line, "105 / 420 片 · 4.0 MB");
    }

    #[test]
    fn changed_file_can_use_another_link_without_reporting_expiry() {
        let mut failed = row(
            Status::Failed(Failure {
                kind: FailureKind::SourceChanged,
                message: String::new(),
                detail: None,
            }),
            false,
            None,
        );
        failed.task.spec.kind = Kind::File(solen_app::FileSpec {
            path: "/m/talk.zip".into(),
            expected: solen_app::Expected::default(),
            chunk_size: None,
        });
        let seen = crate::stage::scene(&failed, &around(), None);
        assert!(seen.source_recovery);
        assert_eq!(seen.trouble.unwrap().reason, "文件内容与已下载部分不符");
        assert!(matches!(
            seen.acts.last(),
            Some(crate::stage::Act::ReplaceSubmitInput)
        ));
        failed.task.work_dir = None;
        assert!(!scene(&failed, &around()).source_recovery);
    }

    /// 暂停的直播录制写已录的时长，不写百分比。
    #[test]
    fn paused_recordings_show_recorded_time() {
        let mut paused = row(Status::Paused, true, None);
        paused.disk = Disk::Read(Some(saved(40, true)));
        let seen = scene(&paused, &around());
        assert_eq!(number(&seen), "00:40");
        assert_eq!(seen.readout.line, "已录 · 4.0 MB");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_cookies_denied_shows_scope_explanation_and_recheck_warning() {
        let denied = Failure {
            kind: FailureKind::WebCookiesDenied,
            message: "系统拒绝访问 Chrome 的数据目录".into(),
            detail: None,
        };
        let failed = row(Status::Failed(denied), false, None);
        let mut ctx = around();
        let initial = scene(&failed, &ctx).trouble.unwrap();
        assert_eq!(initial.reason, "没有权限读取浏览器的登录信息");
        assert!(initial.advice.contains("完全磁盘访问权限"));
        assert!(initial.advice.contains("范围超出浏览器数据"));
        assert!(initial.warning.is_none());
        assert!(initial.plugin.is_none());

        ctx.disk_access = crate::disk_access::TaskGuideState {
            opened: true,
            recheck_denied: Some("系统拒绝访问 Chrome 的数据目录".into()),
            needs_relaunch: true,
        };
        let rechecked = scene(&failed, &ctx).trouble.unwrap();
        let warning = rechecked.warning.unwrap();
        assert!(warning.contains("仍无法读取：系统拒绝访问 Chrome 的数据目录"));
        assert!(warning.contains("重新打开 Solen"));
    }

    #[test]
    fn webview2_missing_failure_renders_runtime_guidance_instead_of_network_error() {
        let missing = Failure {
            kind: FailureKind::Network,
            message: crate::pages::engine::webview2_missing_message(),
            detail: None,
        };
        let failed = row(Status::Failed(missing), false, None);
        let seen = crate::stage::scene(&failed, &around(), None);
        assert!(matches!(&seen.readout.big, Big::Phrase(text) if text == "WebView2"));
        let trouble = seen.trouble.unwrap();
        assert_eq!(trouble.reason, "缺少 Microsoft Edge WebView2 运行时");
        assert!(trouble.advice.contains("Evergreen Bootstrapper"));
        assert_eq!(seen.acts.last(), Some(&crate::stage::Act::DownloadWebView2));
    }

    #[test]
    fn clip_failures_render_duration_guidance_and_promote_reconfigure_action() {
        let beyond = Failure::with_detail(
            FailureKind::Unrecoverable,
            solen_app::FailureDetail::ClipBeyondEnd {
                duration_ms: 12_000,
            },
        );
        let failed = row(Status::Failed(beyond), false, None);
        let seen = crate::stage::scene(&failed, &around(), None);
        assert!(matches!(&seen.readout.big, Big::Phrase(s) if s == "起点越界"));
        let trouble = seen.trouble.unwrap();
        assert_eq!(trouble.reason, "截取起始时间超出视频总时长");
        assert!(trouble.advice.contains("00:12"), "{}", trouble.advice);
        assert_eq!(
            seen.acts.last(),
            Some(&crate::stage::Act::ReconfigureClip { adjust_clip: true })
        );

        let live_clip = Failure::with_detail(
            FailureKind::Unrecoverable,
            solen_app::FailureDetail::ClipLive,
        );
        let failed_live = row(Status::Failed(live_clip), false, None);
        let seen_live = crate::stage::scene(&failed_live, &around(), None);
        assert_eq!(
            seen_live.acts.last(),
            Some(&crate::stage::Act::ReconfigureClip { adjust_clip: false })
        );
    }

    #[test]
    fn plain_message_failures_use_backend_text_before_generic_fallback() {
        let mapped_fail = Failure::new(
            FailureKind::Plugin,
            "插件无法运行：hello 自检超过 10 秒未响应",
        );
        assert_eq!(
            localized_failure_text(&mapped_fail, solen_app::Language::Hant),
            "外掛無法執行：hello 自我檢查超過 10 秒未回應"
        );
        assert_eq!(
            localized_failure_text(&mapped_fail, solen_app::Language::English),
            "Plugin cannot run: hello self-check timed out after 10 s"
        );

        // 未命中翻译的纯中文第三方插件错误在英文界面仍安全回退到类型标准英文文案
        let unmapped_cjk = Failure::new(FailureKind::Plugin, "第三方脚本自定义中文报错");
        assert_eq!(
            localized_failure_text(&unmapped_cjk, solen_app::Language::English),
            unmapped_cjk.text(solen_app::Language::English)
        );
    }
}
