//! 把 wry 的原生网页视图放进 GPUI 窗口：随布局摆位置、在被裁掉时藏起来，挡住的区域不让下面的 GPUI 内容收到点击；
//! 另取网页引擎的 Cookie 存储（[`cookies`]）。嵌入的部分源自 gpui-webview 0.9.1（© Longbridge，Apache-2.0，全文见本
//! crate 的 LICENSE-APACHE），改为依赖官方 wry，只留不用窗口合成时用到的部分。
//!
//! 原生视图直接挂在窗口上：它盖住所在区域里的 GPUI 内容（弹层、提示也盖住），也不能被部分裁剪（容器只裁掉一部分时它
//! 照样占满原来的区域），整个移出可见区域时才藏起来。不画它的那一帧它不会自己消失：换掉所在的视图时由使用方调
//! [`WebView::hide`]。

mod agent;
pub mod cookies;
mod events;

pub use agent::user_agent;
pub use events::Event;
#[cfg(target_os = "linux")]
pub use linux::apply_dark_window_theme;
pub use proxy::{PROXY_FIXED_FOR_PROCESS, WebProxy, custom_proxy_supported};
#[cfg(target_os = "linux")]
mod linux;
mod media;
mod proxy;

/// wry 的网页消息（`with_ipc_handler` 收到的）是哪个框架发的：macOS 上为那个框架的地址；Windows 上只有顶层框架能发，
/// 为顶层页面的地址；Linux 上 wry 给的总是顶层页面的地址、认不出是哪个框架发的，为 None。地址由网页引擎给出，页面
/// 伪造不了。
pub fn ipc_frame(request: &wry::http::Request<String>) -> Option<String> {
    (!cfg!(target_os = "linux")).then(|| request.uri().to_string())
}

#[cfg(target_os = "linux")]
use std::cell::Cell;
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use gpui_kit::{
    App, Bounds, ContentMask, Element, ElementId, Entity, GlobalElementId, Hitbox, HitboxBehavior,
    InspectorElementId, IntoElement, LayoutId, MouseDownEvent, ParentElement as _, Pixels, Render,
    Size, Style, Styled as _, Window, div,
};
use wry::Rect;

/// 保留 GPUI 窗口和它的子视图。Windows 的 GPUI 应用级 hide 不改变窗口可见性。
#[cfg(target_os = "windows")]
pub fn set_window_visible(window: &Window, visible: bool) -> gpui_kit::Result<()> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_SHOW, ShowWindowAsync};
    use wry::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let RawWindowHandle::Win32(handle) = HasWindowHandle::window_handle(window)?.as_raw() else {
        unreachable!("Windows 上 GPUI 必须提供 Win32 窗口句柄");
    };
    let hwnd = HWND(handle.hwnd.get() as *mut _);
    let command = if visible { SW_SHOW } else { SW_HIDE };
    // SAFETY: 调用时 GPUI 窗口仍被借用，句柄属于本窗口；不缓存句柄，显示消息由系统投递。
    unsafe { ShowWindowAsync(hwnd, command) }.ok()?;
    Ok(())
}

/// 在 Windows 交互式桌面会话中弹出原生错误提示框；若当前进程不在可见窗口站（如服务 / Session 0）则静默跳过，
/// 避免无界面的后台进程永久阻塞。用于 GPUI 窗口尚未就绪或无法打开时的致命启动错误与未捕获崩溃提示。
#[cfg(target_os = "windows")]
pub fn show_error_dialog(title: &str, message: &str) {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt as _;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::StationsAndDesktops::{
        GetProcessWindowStation, GetUserObjectInformationW, UOI_FLAGS, USEROBJECTFLAGS,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        MB_ICONERROR, MB_OK, MB_SETFOREGROUND, MB_TOPMOST, MessageBoxW, WSF_VISIBLE,
    };
    use windows::core::PCWSTR;

    // SAFETY: Win32 只读查询当前进程的窗口站句柄，不需要传入指针且返回句柄归系统所有、无需关闭。
    let Ok(winsta) = (unsafe { GetProcessWindowStation() }) else {
        return;
    };
    if winsta.is_invalid() {
        return;
    }
    let mut flags = USEROBJECTFLAGS::default();
    let size = std::mem::size_of::<USEROBJECTFLAGS>() as u32;
    // SAFETY: `winsta` 刚由系统返回且非无效，`flags` 为有效可写栈内存且长度精确匹配 `USEROBJECTFLAGS`。
    let queried = unsafe {
        GetUserObjectInformationW(
            HANDLE(winsta.0),
            UOI_FLAGS,
            Some((&raw mut flags).cast::<c_void>()),
            size,
            None,
        )
    };
    if queried.is_err() || (flags.dwFlags & (WSF_VISIBLE as u32)) == 0 {
        return;
    }

    let caption: Vec<u16> = std::ffi::OsStr::new(title)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let body: Vec<u16> = std::ffi::OsStr::new(message)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: `body` 与 `caption` 均为以 NUL 结尾的 UTF-16 缓冲，在同步调用期间保持存活。
    let _result = unsafe {
        MessageBoxW(
            None,
            PCWSTR(body.as_ptr()),
            PCWSTR(caption.as_ptr()),
            MB_OK | MB_ICONERROR | MB_SETFOREGROUND | MB_TOPMOST,
        )
    };
}

/// 微软官方 Microsoft Edge WebView2 Runtime 下载页（含常青版引导安装器与独立安装包）。
pub const WEBVIEW2_DOWNLOAD_URL: &str =
    "https://developer.microsoft.com/microsoft-edge/webview2/#download-section";

/// 创建原生网页视图失败时的结构化错误。
#[derive(Debug)]
pub enum WebViewError {
    /// Windows 未安装 Microsoft Edge WebView2 Runtime（如 `HRESULT(0x80070002)` 找不到文件或 COM 类未注册）。
    RuntimeMissing { detail: String },
    /// 其他底层 `wry` 错误。
    Other(wry::Error),
}

impl std::fmt::Display for WebViewError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WebViewError::RuntimeMissing { detail } => {
                write!(f, "WebView2 Runtime missing: {detail}")
            }
            WebViewError::Other(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for WebViewError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            WebViewError::RuntimeMissing { .. } => None,
            WebViewError::Other(error) => Some(error),
        }
    }
}

impl From<wry::Error> for WebViewError {
    fn from(error: wry::Error) -> Self {
        #[cfg(target_os = "windows")]
        if let wry::Error::WebView2Error(webview2_com::Error::WindowsError(ref win_err)) = error
            && is_webview2_runtime_missing_hresult(win_err.code().0)
        {
            return WebViewError::RuntimeMissing {
                detail: error.to_string(),
            };
        }
        WebViewError::Other(error)
    }
}

/// 判断 Windows `HRESULT` 是否对应缺少 WebView2 Runtime（`ERROR_FILE_NOT_FOUND` / `ERROR_PATH_NOT_FOUND` /
/// `REGDB_E_CLASSNOTREG`）。
#[cfg(any(target_os = "windows", test))]
fn is_webview2_runtime_missing_hresult(code: i32) -> bool {
    const ERROR_FILE_NOT_FOUND: u32 = 0x8007_0002;
    const ERROR_PATH_NOT_FOUND: u32 = 0x8007_0003;
    const REGDB_E_CLASSNOTREG: u32 = 0x8004_0154;
    matches!(
        code as u32,
        ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND | REGDB_E_CLASSNOTREG
    )
}

/// 摆放网页时几件事各自最近一次没做成的原因，做成后清掉；各记各的，一件做成了不清掉另一件的原因。
#[derive(Default)]
struct Troubles {
    /// 摆到布局给的位置、显示出来
    place: Option<String>,
    /// 点在网页外时把键盘焦点交还窗口
    focus: Option<String>,
    /// 页面缩放对齐窗口的缩放：只有 Linux 要对齐，别的平台总为 None
    scale: Option<String>,
}

/// 放在 GPUI 窗口里的网页。
pub struct WebView {
    webview: Rc<wry::WebView>,
    /// 画的过程中报不出错误，放在这里由使用方显示
    troubles: RefCell<Troubles>,
    /// GPUI 的缩放倍数，页面的缩放按它对齐（GDK 只支持整数倍）
    #[cfg(target_os = "linux")]
    scale_factor: Cell<f32>,
    /// 页面所在区域的左上角（窗口坐标），把页面上的点击转给 GPUI 时用
    #[cfg(target_os = "linux")]
    origin: Rc<Cell<gpui_kit::Point<Pixels>>>,
    /// 持有期间 GPUI 驱动 GTK 的主循环
    #[cfg(target_os = "linux")]
    _gtk: linux::GtkUser,
    /// 接着网页引擎事件的东西（见 [`events::Hooks`]）：放在网页之后，网页先释放
    _hooks: events::Hooks,
    /// 自定义用户数据目录对应的上下文（如 Windows WebView2 的 `<data_root>/webview`）：放在 `webview` 之后保证后释放
    _context: Option<wry::WebContext>,
}

impl Drop for WebView {
    /// 视图本身随最后一个引用释放；先藏起来，不让它在窗口里多留一帧。
    fn drop(&mut self) {
        // 释放时没有调用方能处理；藏不起来的视图随窗口一起销毁
        let _hidden = self.webview.set_visible(false);
    }
}

impl WebView {
    /// 经 `configure` 配置 `WebViewBuilder`（不带地址）后在 `window` 里建网页，做好各平台 wry 要的准备，设好代理
    /// `proxy` 后加载 `url`；`data_dir` 为 Some 时通过 [`wry::WebContext`] 指定网页引擎的用户数据目录（Windows 上放进
    /// 应用的数据根目录，避免落到程序旁 `<程序名>.WebView2`）。网页引擎有 wry 不报的事件（见 [`Event`]）时在界面线程上
    /// 调 `on_event`。`proxy` 要是这个平台设得了的（[`custom_proxy_supported`]），否则是调用方的缺陷，中止。Linux 上窗口
    /// 要跑在 X11（含 XWayland）上，Wayland 窗口报错；GTK 在这里初始化，有网页期间由 GPUI 驱动它的主循环。
    pub fn build(
        data_dir: Option<PathBuf>,
        configure: impl for<'a> FnOnce(wry::WebViewBuilder<'a>) -> wry::WebViewBuilder<'a>,
        url: &str,
        proxy: &WebProxy,
        on_event: impl Fn(Event) + 'static,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Self, WebViewError> {
        if let Err(reason) = proxy::supported(proxy) {
            panic!("调用方要先确认网页代理受支持：{reason}");
        }
        let mut context = data_dir.map(|dir| wry::WebContext::new(Some(dir)));
        let builder = match context.as_mut() {
            Some(context) => wry::WebViewBuilder::new_with_web_context(context),
            None => wry::WebViewBuilder::new(),
        };
        let builder = configure(builder);
        let report: events::Report = Rc::new(on_event);
        let builder = events::before_build(builder, &report);
        let builder = proxy::before_build(builder, proxy);
        #[cfg(target_os = "linux")]
        let (webview, gtk) = {
            let parent = linux::X11Parent::new(window)?;
            let gtk = linux::GtkUser::new(cx)?;
            (builder.build_as_child(&parent)?, gtk)
        };
        #[cfg(not(target_os = "linux"))]
        let webview = builder.build_as_child(&*window)?;
        let hooks = events::after_build(&webview, &report)?;
        proxy::after_build(&webview, proxy);
        webview.load_url(url)?;
        // 第一次布局之前先不占地方
        webview.set_bounds(Rect::default())?;
        #[cfg(target_os = "linux")]
        let origin = Rc::new(Cell::new(gpui_kit::Point::default()));
        #[cfg(target_os = "linux")]
        {
            linux::forward_mouse_down(&webview, origin.clone(), window, cx);
            linux::match_scale_factor(&webview, window.scale_factor())?;
        }
        #[cfg(not(target_os = "linux"))]
        let _ = cx;
        Ok(WebView {
            webview: Rc::new(webview),
            troubles: RefCell::new(Troubles::default()),
            #[cfg(target_os = "linux")]
            scale_factor: Cell::new(window.scale_factor()),
            #[cfg(target_os = "linux")]
            origin,
            #[cfg(target_os = "linux")]
            _gtk: gtk,
            _hooks: hooks,
            _context: context,
        })
    }

    /// 底层的 wry 网页。
    pub fn raw(&self) -> &wry::WebView {
        &self.webview
    }

    /// 摆放、交还焦点与对齐缩放（Linux）最近没做成的原因，几件都没做成时用「；」连起来；都做成了为 None。
    pub fn trouble(&self) -> Option<String> {
        let troubles = self.troubles.borrow();
        let reasons: Vec<&str> = [&troubles.place, &troubles.focus, &troubles.scale]
            .into_iter()
            .flatten()
            .map(String::as_str)
            .collect();
        (!reasons.is_empty()).then(|| reasons.join("；"))
    }

    /// 让网页里全部的视频与音频不出声（`silenced`）或恢复，由网页引擎做，页面自己的脚本挡不住：macOS 上为暂停，期间
    /// 页面也播不了；Windows、Linux 上为静音，视频照常播放、下载。做不到时为原因。
    pub fn silence_media(&self, silenced: bool) -> Result<(), String> {
        media::silence(&self.webview, silenced)
    }

    /// 藏起网页（页面照旧留着）：所在的视图不再显示时调，下次画出来时重新摆出来。
    pub fn hide(&self) -> wry::Result<()> {
        self.webview.set_visible(false)
    }

    /// 按页面区域 `document` 与继承下来的裁剪区 `clip` 摆放：完全在裁剪区外时藏起来（页面照旧留着）。
    fn place(&self, document: Bounds<Pixels>, clip: Bounds<Pixels>) -> wry::Result<bool> {
        if document.intersect(&clip).is_empty() {
            self.webview.set_visible(false)?;
            return Ok(false);
        }
        #[cfg(target_os = "linux")]
        let rect = linux::device_bounds(document, self.scale_factor.get());
        #[cfg(not(target_os = "linux"))]
        let rect = Rect {
            position: wry::dpi::LogicalPosition::new(
                f64::from(document.origin.x),
                f64::from(document.origin.y),
            )
            .into(),
            size: wry::dpi::LogicalSize::new(
                f64::from(document.size.width),
                f64::from(document.size.height),
            )
            .into(),
        };
        self.webview.set_bounds(rect)?;
        self.webview.set_visible(true)?;
        Ok(true)
    }

    /// 记下一件事（`slot` 取出它在 [`Troubles`] 里的那一项）的结果 `result`，`what` 为没做成时的说法；原因有变化时
    /// 返回 true，要重画才显示得出来。
    fn record(
        &self,
        slot: fn(&mut Troubles) -> &mut Option<String>,
        result: wry::Result<()>,
        what: &str,
    ) -> bool {
        let reason = result.err().map(|error| format!("{what}：{error}"));
        let mut troubles = self.troubles.borrow_mut();
        let slot = slot(&mut troubles);
        let changed = *slot != reason;
        *slot = reason;
        changed
    }
}

impl Render for WebView {
    fn render(&mut self, _: &mut Window, cx: &mut gpui_kit::Context<Self>) -> impl IntoElement {
        div().size_full().child(WebViewElement {
            view: cx.entity(),
            webview: self.webview.clone(),
        })
    }
}

/// 摆放原生网页视图的元素。
struct WebViewElement {
    view: Entity<WebView>,
    webview: Rc<wry::WebView>,
}

impl IntoElement for WebViewElement {
    type Element = WebViewElement;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for WebViewElement {
    type RequestLayoutState = ();
    type PrepaintState = Option<Hitbox>;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let style = Style {
            size: Size::full(),
            flex_shrink: 1.,
            ..Default::default()
        };
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let view = self.view.read(cx);
        let mut changed = false;
        #[cfg(target_os = "linux")]
        {
            if view.scale_factor.replace(window.scale_factor()) != window.scale_factor() {
                let matched = linux::match_scale_factor(&view.webview, window.scale_factor());
                changed |= view.record(|t| &mut t.scale, matched, "网页缩放没能对齐窗口");
            }
            view.origin.set(bounds.origin);
        }
        let clip = window.content_mask().bounds;
        let placed = view.place(bounds, clip);
        let hitbox = match &placed {
            // 原生视图盖住这一块，下面的 GPUI 内容不该收到点击
            Ok(true) => {
                Some(window.insert_hitbox(bounds.intersect(&clip), HitboxBehavior::BlockMouse))
            }
            Ok(false) | Err(_) => None,
        };
        changed |= view.record(|t| &mut t.place, placed.map(|_| ()), "网页没能摆到位置上");
        if changed {
            // 原因随下一帧显示出来；原因不再变时不再请求
            window.refresh();
        }
        hitbox
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        hitbox: &mut Self::PrepaintState,
        window: &mut Window,
        _: &mut App,
    ) {
        let bounds = hitbox.as_ref().map_or(bounds, |hitbox| hitbox.bounds);
        let view = self.view.clone();
        let webview = self.webview.clone();
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            window.on_mouse_event(move |event: &MouseDownEvent, _, window, cx| {
                // 点在网页外面时把键盘焦点交还窗口，输入框才收得到字
                if !bounds.contains(&event.position) {
                    let returned = webview.focus_parent();
                    if view
                        .read(cx)
                        .record(|t| &mut t.focus, returned, "键盘焦点没能交还窗口")
                    {
                        window.refresh();
                    }
                }
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::is_webview2_runtime_missing_hresult;

    #[test]
    fn recognizes_windows_webview2_runtime_missing_hresults() {
        assert!(is_webview2_runtime_missing_hresult(0x8007_0002_u32 as i32));
        assert!(is_webview2_runtime_missing_hresult(0x8007_0003_u32 as i32));
        assert!(is_webview2_runtime_missing_hresult(0x8004_0154_u32 as i32));
        assert!(!is_webview2_runtime_missing_hresult(0));
        assert!(!is_webview2_runtime_missing_hresult(0x8007_0005_u32 as i32));
    }
}
