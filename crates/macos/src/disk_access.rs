//! macOS「完全磁盘访问权限」原生悬浮窗（`NSPanel`）：
//! 浮在系统设置窗口之上、不抢焦点、可拖动、支持通过 `NSDraggingSource` 直接将正在运行的 `Solen.app` 拖入系统设置列表，
//! 并通过 `CGWindowListCopyWindowInfo` 贴靠在系统设置窗口右侧（放不下时贴左侧，取不到位置时置于屏幕右上角）。

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::path::PathBuf;
use std::rc::Rc;

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSAttributedStringNSExtendedStringDrawing, NSAttributedStringNSStringDrawing,
    NSBackingStoreType, NSBezierPath, NSColor, NSDragOperation, NSDraggingContext, NSDraggingItem,
    NSDraggingSession, NSDraggingSource, NSEvent, NSFont, NSFontAttributeName, NSFontWeightMedium,
    NSFontWeightRegular, NSFontWeightSemibold, NSForegroundColorAttributeName, NSImage,
    NSLineBreakMode, NSMutableParagraphStyle, NSPanel, NSParagraphStyleAttributeName,
    NSRunningApplication, NSScreen, NSStringDrawingOptions, NSTextAlignment, NSTrackingArea,
    NSTrackingAreaOptions, NSView, NSWindowCollectionBehavior, NSWindowStyleMask,
};
use objc2_core_foundation::{
    CFDictionary, CFNumber, CFNumberType, CFString, CFType, CGFloat, CGPoint, CGRect, CGSize,
};
use objc2_core_graphics::{
    CGWindowListCopyWindowInfo, CGWindowListOption, kCGNullWindowID, kCGWindowBounds,
    kCGWindowLayer, kCGWindowOwnerPID,
};
use objc2_foundation::{
    NSArray, NSAttributedString, NSData, NSDictionary, NSObjectProtocol, NSPoint, NSRect, NSSize,
    NSString, NSURL,
};

/// 面板固定宽度（pt），与设计稿 D1 / D2 一致。
const PANEL_WIDTH: f64 = 340.0;
/// 面板外圆角半径（pt）。
const PANEL_RADIUS: f64 = 16.0;
/// 面板内边距（pt）。
const PAD_X: f64 = 18.0;
const PAD_TOP: f64 = 18.0;
const PAD_BOTTOM: f64 = 16.0;
/// 面板与系统设置窗口之间的间距（pt）。
const SETTINGS_GAP: f64 = 14.0;
/// 找不到系统设置窗口时距屏幕右上角的边距（pt）。
const FALLBACK_MARGIN: f64 = 24.0;
/// `NSFloatingWindowLevel` 在 AppKit 中的整数值（`kCGFloatingWindowLevel = 3`）。
const FLOATING_WINDOW_LEVEL: isize = 3;
/// 启动文件拖拽前的最小移动距离（pt）。
const DRAG_THRESHOLD: f64 = 4.0;
/// 系统设置（macOS Ventura+）Bundle Identifier。
const SYSTEM_SETTINGS_BUNDLE_ID: &str = "com.apple.systempreferences";

/// 悬浮窗的配色（sRGB `0xRRGGBB`），随主程序当前主题（日蚀 / 血月）同步。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuidePalette {
    pub bg: u32,
    pub ink: u32,
    pub accent: u32,
    pub on_accent: u32,
    pub warn: u32,
}

/// 悬浮窗展示所需的全部文案、配色与状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuideContent {
    pub palette: GuidePalette,
    pub title: String,
    pub close_tooltip: String,
    pub step_heading: String,
    pub app_name: String,
    pub drag_hint: String,
    pub alt_hint: String,
    pub scope_note: String,
    pub warning: Option<String>,
    pub primary_label: String,
    pub primary_is_relaunch: bool,
    pub primary_busy: bool,
    pub secondary_recheck_label: Option<String>,
    pub builtin_login_label: String,
    pub drag_app_path: Option<PathBuf>,
    pub icon_png: &'static [u8],
}

/// 用户在原生悬浮窗上触发的操作。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuideEvent {
    Recheck,
    Relaunch,
    SwitchToLogin,
    Closed,
}

/// 屏幕坐标系中的矩形（`x`, `y`, `width`, `height`）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Rect {
    fn contains(self, px: f64, py: f64) -> bool {
        px >= self.x && px <= self.x + self.width && py >= self.y && py <= self.y + self.height
    }

    fn to_ns(self) -> NSRect {
        NSRect::new(
            NSPoint::new(self.x, self.y),
            NSSize::new(self.width, self.height),
        )
    }
}

/// 将 Quartz 全局坐标（主屏左上角原点，Y 向下）转换为 AppKit 屏幕坐标（主屏左下角原点，Y 向上）。
pub fn quartz_to_appkit(quartz: Rect, primary_screen_height: f64) -> Rect {
    Rect {
        x: quartz.x,
        y: primary_screen_height - quartz.y - quartz.height,
        width: quartz.width,
        height: quartz.height,
    }
}

/// 计算悬浮窗在 AppKit 屏幕坐标系（左下角原点，Y 向上）中的左下角位置：
/// 1. 有系统设置窗口时优先贴其右侧（间距 `14 pt`），顶边对齐；
/// 2. 右侧放不下时贴其左侧（间距 `14 pt`），顶边对齐；
/// 3. 两侧均放不下或未找到系统设置窗口时，置于 `screen_visible` 右上角（边距 `24 pt`）。
pub fn compute_panel_origin(
    panel_size: (f64, f64),
    settings_window: Option<Rect>,
    screen_visible: Rect,
) -> (f64, f64) {
    let (panel_w, panel_h) = panel_size;
    let min_x = screen_visible.x;
    let max_x = (screen_visible.x + screen_visible.width - panel_w).max(min_x);
    let min_y = screen_visible.y;
    let max_y = (screen_visible.y + screen_visible.height - panel_h).max(min_y);

    if let Some(sys) = settings_window {
        let aligned_y = (sys.y + sys.height - panel_h).clamp(min_y, max_y);
        let right_x = sys.x + sys.width + SETTINGS_GAP;
        if right_x + panel_w <= screen_visible.x + screen_visible.width {
            return (right_x.clamp(min_x, max_x), aligned_y);
        }
        let left_x = sys.x - SETTINGS_GAP - panel_w;
        if left_x >= screen_visible.x {
            return (left_x.clamp(min_x, max_x), aligned_y);
        }
    }

    let fallback_x =
        (screen_visible.x + screen_visible.width - panel_w - FALLBACK_MARGIN).clamp(min_x, max_x);
    let fallback_y =
        (screen_visible.y + screen_visible.height - panel_h - FALLBACK_MARGIN).clamp(min_y, max_y);
    (fallback_x, fallback_y)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HitArea {
    Close,
    DragTile,
    Primary,
    SecondaryRecheck,
    BuiltinLogin,
}

#[derive(Debug, Clone)]
struct Layout {
    total_height: f64,
    title_rect: Rect,
    close_rect: Rect,
    step_rect: Rect,
    tile_rect: Rect,
    icon_rect: Rect,
    app_name_rect: Rect,
    drag_hint_rect: Rect,
    alt_hint_rect: Rect,
    scope_rect: Rect,
    warning_rect: Option<Rect>,
    primary_rect: Rect,
    secondary_rect: Option<Rect>,
    login_rect: Rect,
}

impl Layout {
    fn hit(&self, x: f64, y: f64) -> Option<HitArea> {
        if self.close_rect.contains(x, y) {
            return Some(HitArea::Close);
        }
        if self.tile_rect.contains(x, y) {
            return Some(HitArea::DragTile);
        }
        if self.primary_rect.contains(x, y) {
            return Some(HitArea::Primary);
        }
        if self.secondary_rect.is_some_and(|r| r.contains(x, y)) {
            return Some(HitArea::SecondaryRecheck);
        }
        if self.login_rect.contains(x, y) {
            return Some(HitArea::BuiltinLogin);
        }
        None
    }
}

struct ViewState {
    content: RefCell<GuideContent>,
    layout: RefCell<Layout>,
    hovered: Cell<Option<HitArea>>,
    pressed: Cell<Option<HitArea>>,
    mouse_down_at: Cell<Option<(f64, f64)>>,
    dragging_started: Cell<bool>,
    tracking: RefCell<Option<Retained<NSTrackingArea>>>,
    icon_image: RefCell<Option<Retained<NSImage>>>,
    user_moved: Rc<Cell<bool>>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[ivars = ViewState]
    struct SolenGuideView;

    unsafe impl NSObjectProtocol for SolenGuideView {}

    unsafe impl NSDraggingSource for SolenGuideView {
        #[unsafe(method(draggingSession:sourceOperationMaskForDraggingContext:))]
        fn dragging_session_source_operation_mask(
            &self,
            _session: &NSDraggingSession,
            _context: NSDraggingContext,
        ) -> NSDragOperation {
            NSDragOperation::Copy
                .union(NSDragOperation::Link)
                .union(NSDragOperation::Generic)
        }
    }

    impl SolenGuideView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        #[unsafe(method(updateTrackingAreas))]
        fn update_tracking_areas(&self) {
            // SAFETY: 调用父类 `NSView::updateTrackingAreas` 是标准 AppKit 重写约定。
            let () = unsafe { msg_send![super(self), updateTrackingAreas] };
            let mut slot = self.ivars().tracking.borrow_mut();
            if let Some(old) = slot.take() {
                self.removeTrackingArea(&old);
            }
            let options = NSTrackingAreaOptions::MouseMoved
                .union(NSTrackingAreaOptions::MouseEnteredAndExited)
                .union(NSTrackingAreaOptions::ActiveAlways)
                .union(NSTrackingAreaOptions::InVisibleRect);
            // SAFETY: `self` 在追踪区域存活期间有效，且 `owner` 仅弱引用本视图；`userInfo` 为 None。
            let area = unsafe {
                NSTrackingArea::initWithRect_options_owner_userInfo(
                    NSTrackingArea::alloc(),
                    NSRect::ZERO,
                    options,
                    Some(self),
                    None,
                )
            };
            self.addTrackingArea(&area);
            *slot = Some(area);
        }

        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: NSRect) {
            self.paint();
        }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, event: &NSEvent) {
            let point = self.convertPoint_fromView(event.locationInWindow(), None);
            let next = self.ivars().layout.borrow().hit(point.x, point.y);
            if self.ivars().hovered.replace(next) != next {
                self.setNeedsDisplay(true);
            }
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, _event: &NSEvent) {
            if self.ivars().hovered.replace(None).is_some() {
                self.setNeedsDisplay(true);
            }
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, event: &NSEvent) {
            let point = self.convertPoint_fromView(event.locationInWindow(), None);
            let hit = self.ivars().layout.borrow().hit(point.x, point.y);
            self.ivars().dragging_started.set(false);
            match hit {
                Some(HitArea::DragTile) => {
                    let can_drag = self.ivars().content.borrow().drag_app_path.is_some();
                    if can_drag {
                        self.ivars().pressed.set(Some(HitArea::DragTile));
                        self.ivars().mouse_down_at.set(Some((point.x, point.y)));
                    } else if let Some(window) = self.window() {
                        self.ivars().user_moved.set(true);
                        window.performWindowDragWithEvent(event);
                    }
                }
                Some(area) => {
                    self.ivars().pressed.set(Some(area));
                    self.ivars().mouse_down_at.set(Some((point.x, point.y)));
                    self.setNeedsDisplay(true);
                }
                None => {
                    if let Some(window) = self.window() {
                        self.ivars().user_moved.set(true);
                        window.performWindowDragWithEvent(event);
                    }
                }
            }
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, event: &NSEvent) {
            if self.ivars().pressed.get() != Some(HitArea::DragTile)
                || self.ivars().dragging_started.get()
            {
                return;
            }
            let Some((start_x, start_y)) = self.ivars().mouse_down_at.get() else {
                return;
            };
            let point = self.convertPoint_fromView(event.locationInWindow(), None);
            let dx = point.x - start_x;
            let dy = point.y - start_y;
            if dx * dx + dy * dy < DRAG_THRESHOLD * DRAG_THRESHOLD {
                return;
            }
            let path = self.ivars().content.borrow().drag_app_path.clone();
            let Some(path) = path else {
                return;
            };
            self.ivars().dragging_started.set(true);
            self.ivars().pressed.set(None);
            self.start_file_drag(&path, event);
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, event: &NSEvent) {
            let pressed = self.ivars().pressed.replace(None);
            self.ivars().mouse_down_at.set(None);
            self.setNeedsDisplay(true);
            let Some(area) = pressed else {
                return;
            };
            if area == HitArea::DragTile {
                return;
            }
            let point = self.convertPoint_fromView(event.locationInWindow(), None);
            let hit = self.ivars().layout.borrow().hit(point.x, point.y);
            if hit != Some(area) {
                return;
            }
            let (is_relaunch, is_busy) = {
                let c = self.ivars().content.borrow();
                (c.primary_is_relaunch, c.primary_busy)
            };
            match area {
                HitArea::Close => {
                    if let Some(window) = self.window() {
                        window.orderOut(None);
                    }
                    emit(GuideEvent::Closed);
                }
                HitArea::Primary if !is_busy => {
                    emit(if is_relaunch {
                        GuideEvent::Relaunch
                    } else {
                        GuideEvent::Recheck
                    });
                }
                HitArea::SecondaryRecheck if !is_busy => {
                    emit(GuideEvent::Recheck);
                }
                HitArea::BuiltinLogin => {
                    emit(GuideEvent::SwitchToLogin);
                }
                HitArea::Primary | HitArea::SecondaryRecheck | HitArea::DragTile => {}
            }
        }
    }
);

impl SolenGuideView {
    fn new(
        mtm: MainThreadMarker,
        content: GuideContent,
        user_moved: Rc<Cell<bool>>,
    ) -> Retained<Self> {
        let icon_image = load_icon_image(content.icon_png);
        let layout = compute_layout(&content);
        let frame = NSRect::new(NSPoint::ZERO, NSSize::new(PANEL_WIDTH, layout.total_height));
        let this = mtm.alloc::<Self>().set_ivars(ViewState {
            content: RefCell::new(content),
            layout: RefCell::new(layout),
            hovered: Cell::new(None),
            pressed: Cell::new(None),
            mouse_down_at: Cell::new(None),
            dragging_started: Cell::new(false),
            tracking: RefCell::new(None),
            icon_image: RefCell::new(icon_image),
            user_moved,
        });
        // SAFETY: `initWithFrame:` 是 `NSView` 的指定初始化方法，在主线程调用。
        let view: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: frame] };
        view
    }

    fn set_content(&self, content: GuideContent) -> f64 {
        let layout = compute_layout(&content);
        let height = layout.total_height;
        let icon_changed = self.ivars().icon_image.borrow().is_none();
        if icon_changed {
            *self.ivars().icon_image.borrow_mut() = load_icon_image(content.icon_png);
        }
        *self.ivars().content.borrow_mut() = content;
        *self.ivars().layout.borrow_mut() = layout;
        self.setFrameSize(NSSize::new(PANEL_WIDTH, height));
        self.setNeedsDisplay(true);
        height
    }

    fn start_file_drag(&self, path: &std::path::Path, event: &NSEvent) {
        let ns_path = NSString::from_str(&path.to_string_lossy());
        let url = NSURL::fileURLWithPath(&ns_path);
        let writer = ProtocolObject::from_ref(&*url);
        let item = NSDraggingItem::initWithPasteboardWriter(NSDraggingItem::alloc(), writer);
        let icon_rect = self.ivars().layout.borrow().icon_rect.to_ns();
        let icon = self.ivars().icon_image.borrow();
        let contents: Option<&AnyObject> = icon.as_deref().map(|img| {
            let obj: &AnyObject = img;
            obj
        });
        // SAFETY: `contents` 为 `NSImage` 对象（或 None），与 AppKit `setDraggingFrame:contents:` 契约一致。
        unsafe { item.setDraggingFrame_contents(icon_rect, contents) };
        drop(icon);
        let items = NSArray::from_retained_slice(&[item]);
        let source = ProtocolObject::from_ref(self);
        let _session = self.beginDraggingSessionWithItems_event_source(&items, event, source);
    }

    fn paint(&self) {
        let content = self.ivars().content.borrow();
        let layout = self.ivars().layout.borrow();
        let hovered = self.ivars().hovered.get();
        let palette = content.palette;

        let bg = color_rgb(palette.bg, 1.0);
        let ink = color_rgb(palette.ink, 1.0);
        let ink_2 = color_rgb(palette.ink, 0.72);
        let ink_3 = color_rgb(palette.ink, 0.56);
        let rule = color_rgb(palette.ink, 0.10);
        let outline = color_rgb(palette.ink, 0.16);
        let wash = color_rgb(palette.ink, 0.05);
        let hover_bg = color_rgb(palette.ink, 0.08);
        let tile_bg = color_rgb(palette.ink, 0.03);
        let accent = color_rgb(palette.accent, 1.0);
        let on_accent = color_rgb(palette.on_accent, 1.0);
        let warn = color_rgb(palette.warn, 1.0);

        // 1. 面板圆角背景与 1pt outline 描边（无日冕，严格跟随 Solen 材质规范）
        let card = Rect {
            x: 0.5,
            y: 0.5,
            width: PANEL_WIDTH - 1.0,
            height: layout.total_height - 1.0,
        };
        let card_path = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(
            card.to_ns(),
            PANEL_RADIUS,
            PANEL_RADIUS,
        );
        bg.setFill();
        card_path.fill();
        outline.setStroke();
        card_path.setLineWidth(1.0);
        card_path.stroke();

        // 2. 顶行标题与关闭按钮
        draw_text(
            &content.title,
            layout.title_rect,
            15.0,
            FontWeight::Semibold,
            &ink,
            NSTextAlignment::Left,
            21.0,
        );
        if hovered == Some(HitArea::Close) {
            let close_bg = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(
                layout.close_rect.to_ns(),
                8.0,
                8.0,
            );
            hover_bg.setFill();
            close_bg.fill();
        }
        draw_close_icon(
            layout.close_rect,
            if hovered == Some(HitArea::Close) {
                &ink
            } else {
                &ink_3
            },
        );

        // 3. 当前步骤标题
        draw_text(
            &content.step_heading,
            layout.step_rect,
            13.0,
            FontWeight::Medium,
            &ink,
            NSTextAlignment::Left,
            19.0,
        );

        // 4. Solen 拖拽卡片（可拖时虚线主色边框 + 抓手图标；非 .app 开发态实线弱描边）
        let can_drag = content.drag_app_path.is_some();
        let tile_path = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(
            Rect {
                x: layout.tile_rect.x + 0.5,
                y: layout.tile_rect.y + 0.5,
                width: layout.tile_rect.width - 1.0,
                height: layout.tile_rect.height - 1.0,
            }
            .to_ns(),
            12.0,
            12.0,
        );
        if can_drag && hovered == Some(HitArea::DragTile) {
            hover_bg.setFill();
        } else {
            tile_bg.setFill();
        }
        tile_path.fill();
        if can_drag {
            let dash_color = color_rgb(
                palette.accent,
                if hovered == Some(HitArea::DragTile) {
                    0.85
                } else {
                    0.55
                },
            );
            dash_color.setStroke();
            tile_path.setLineWidth(1.0);
            let pattern: [CGFloat; 2] = [5.0, 4.0];
            // SAFETY: `pattern` 指向包含 2 个有效 `CGFloat` 元素的栈数组。
            unsafe { tile_path.setLineDash_count_phase(pattern.as_ptr(), 2, 0.0) };
        } else {
            rule.setStroke();
            tile_path.setLineWidth(1.0);
        }
        tile_path.stroke();

        // 直接绘制 Solen 应用图标（图标源图自身已包含 macOS squircle 形状与安全留白，不再叠加外框）
        if let Some(img) = self.ivars().icon_image.borrow().as_ref() {
            img.drawInRect(layout.icon_rect.to_ns());
        }

        draw_text(
            &content.app_name,
            layout.app_name_rect,
            14.0,
            FontWeight::Semibold,
            &ink,
            NSTextAlignment::Left,
            19.0,
        );
        draw_text(
            &content.drag_hint,
            layout.drag_hint_rect,
            12.0,
            FontWeight::Regular,
            &ink_3,
            NSTextAlignment::Left,
            17.0,
        );
        if can_drag {
            draw_drag_grip(layout.tile_rect, &accent);
        }

        // 5. 备选添加方式说明 + 权限范围说明
        draw_text(
            &content.alt_hint,
            layout.alt_hint_rect,
            12.0,
            FontWeight::Regular,
            &ink_3,
            NSTextAlignment::Left,
            18.0,
        );
        draw_text(
            &content.scope_note,
            layout.scope_rect,
            12.0,
            FontWeight::Regular,
            &ink_3,
            NSTextAlignment::Left,
            18.0,
        );

        // 6. 警告色状态/原因（可选）
        if let (Some(warning), Some(rect)) = (&content.warning, layout.warning_rect) {
            draw_text(
                warning,
                rect,
                12.0,
                FontWeight::Medium,
                &warn,
                NSTextAlignment::Left,
                18.0,
            );
        }

        // 7. 主操作按钮
        let primary_path = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(
            layout.primary_rect.to_ns(),
            10.0,
            10.0,
        );
        let primary_alpha = if content.primary_busy {
            0.45
        } else if hovered == Some(HitArea::Primary) {
            0.90
        } else {
            1.0
        };
        color_rgb(palette.accent, primary_alpha).setFill();
        primary_path.fill();
        let primary_text_rect = Rect {
            x: layout.primary_rect.x + 12.0,
            y: layout.primary_rect.y,
            width: layout.primary_rect.width - 24.0,
            height: layout.primary_rect.height,
        };
        draw_centered_label(
            &content.primary_label,
            primary_text_rect,
            14.0,
            FontWeight::Semibold,
            &on_accent,
        );

        // 8. 可选次按钮（重开态下的「重新检查并继续」）
        if let (Some(label), Some(rect)) = (&content.secondary_recheck_label, layout.secondary_rect)
        {
            let sec_path = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(
                Rect {
                    x: rect.x + 0.5,
                    y: rect.y + 0.5,
                    width: rect.width - 1.0,
                    height: rect.height - 1.0,
                }
                .to_ns(),
                10.0,
                10.0,
            );
            if hovered == Some(HitArea::SecondaryRecheck) && !content.primary_busy {
                hover_bg.setFill();
            } else {
                wash.setFill();
            }
            sec_path.fill();
            outline.setStroke();
            sec_path.setLineWidth(1.0);
            sec_path.stroke();
            let text_rect = Rect {
                x: rect.x + 10.0,
                y: rect.y,
                width: rect.width - 20.0,
                height: rect.height,
            };
            let text_color = if content.primary_busy {
                color_rgb(palette.ink, 0.40)
            } else {
                color_rgb(palette.ink, 0.92)
            };
            draw_centered_label(label, text_rect, 13.5, FontWeight::Medium, &text_color);
        }

        // 9. 底部文字按钮（改用内置网页登录）
        if hovered == Some(HitArea::BuiltinLogin) {
            let login_bg = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(
                layout.login_rect.to_ns(),
                10.0,
                10.0,
            );
            hover_bg.setFill();
            login_bg.fill();
        }
        let login_text_rect = Rect {
            x: layout.login_rect.x + 10.0,
            y: layout.login_rect.y,
            width: layout.login_rect.width - 20.0,
            height: layout.login_rect.height,
        };
        draw_centered_label(
            &content.builtin_login_label,
            login_text_rect,
            13.5,
            FontWeight::Medium,
            if hovered == Some(HitArea::BuiltinLogin) {
                &ink
            } else {
                &ink_2
            },
        );
    }
}

#[derive(Clone, Copy)]
enum FontWeight {
    Regular,
    Medium,
    Semibold,
}

fn make_font(size: f64, weight: FontWeight) -> Retained<NSFont> {
    let w = match weight {
        FontWeight::Regular => {
            // SAFETY: 读取 AppKit 静态常量 `NSFontWeightRegular`。
            unsafe { NSFontWeightRegular }
        }
        FontWeight::Medium => {
            // SAFETY: 读取 AppKit 静态常量 `NSFontWeightMedium`。
            unsafe { NSFontWeightMedium }
        }
        FontWeight::Semibold => {
            // SAFETY: 读取 AppKit 静态常量 `NSFontWeightSemibold`。
            unsafe { NSFontWeightSemibold }
        }
    };
    NSFont::systemFontOfSize_weight(size, w)
}

fn attributed(
    text: &str,
    size: f64,
    weight: FontWeight,
    color: &NSColor,
    align: NSTextAlignment,
    line_height: f64,
) -> Retained<NSAttributedString> {
    let font = make_font(size, weight);
    let para = NSMutableParagraphStyle::new();
    para.setAlignment(align);
    para.setMinimumLineHeight(line_height);
    para.setMaximumLineHeight(line_height);
    para.setLineBreakMode(NSLineBreakMode::ByWordWrapping);

    let font_key = {
        // SAFETY: 读取 AppKit 静态属性名常量。
        unsafe { NSFontAttributeName }
    };
    let color_key = {
        // SAFETY: 读取 AppKit 静态属性名常量。
        unsafe { NSForegroundColorAttributeName }
    };
    let para_key = {
        // SAFETY: 读取 AppKit 静态属性名常量。
        unsafe { NSParagraphStyleAttributeName }
    };
    let font_obj: &AnyObject = &font;
    let color_obj: &AnyObject = color;
    let para_obj: &AnyObject = &para;
    let attrs = NSDictionary::from_slices(
        &[font_key, color_key, para_key],
        &[font_obj, color_obj, para_obj],
    );
    let ns_text = NSString::from_str(text);
    // SAFETY: `attrs` 的键均为有效的 `NSAttributedStringKey`，值与各键对应类型匹配。
    unsafe {
        NSAttributedString::initWithString_attributes(
            NSAttributedString::alloc(),
            &ns_text,
            Some(&attrs),
        )
    }
}

fn measure_text_height(
    text: &str,
    width: f64,
    size: f64,
    weight: FontWeight,
    line_height: f64,
) -> f64 {
    let dummy = NSColor::whiteColor();
    let s = attributed(
        text,
        size,
        weight,
        &dummy,
        NSTextAlignment::Left,
        line_height,
    );
    let bounds = s.boundingRectWithSize_options_context(
        NSSize::new(width, 1000.0),
        NSStringDrawingOptions::UsesLineFragmentOrigin
            .union(NSStringDrawingOptions::UsesFontLeading),
        None,
    );
    bounds.size.height.ceil().max(line_height)
}

fn draw_text(
    text: &str,
    rect: Rect,
    size: f64,
    weight: FontWeight,
    color: &NSColor,
    align: NSTextAlignment,
    line_height: f64,
) {
    let s = attributed(text, size, weight, color, align, line_height);
    s.drawInRect(rect.to_ns());
}

/// 绘制按钮内的单行居中文本：不设置强制 `minimumLineHeight`（避免 AppKit 在基线上方额外填充留白导致文字偏下），
/// 直接按字体自然渲染高度在 `rect` 中垂直居中。
fn draw_centered_label(text: &str, rect: Rect, size: f64, weight: FontWeight, color: &NSColor) {
    let font = make_font(size, weight);
    let para = NSMutableParagraphStyle::new();
    para.setAlignment(NSTextAlignment::Center);
    para.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);

    let font_key = {
        // SAFETY: 读取 AppKit 静态属性名常量。
        unsafe { NSFontAttributeName }
    };
    let color_key = {
        // SAFETY: 读取 AppKit 静态属性名常量。
        unsafe { NSForegroundColorAttributeName }
    };
    let para_key = {
        // SAFETY: 读取 AppKit 静态属性名常量。
        unsafe { NSParagraphStyleAttributeName }
    };
    let font_obj: &AnyObject = &font;
    let color_obj: &AnyObject = color;
    let para_obj: &AnyObject = &para;
    let attrs = NSDictionary::from_slices(
        &[font_key, color_key, para_key],
        &[font_obj, color_obj, para_obj],
    );
    let ns_text = NSString::from_str(text);
    // SAFETY: `attrs` 的键均为有效的 `NSAttributedStringKey`，值与各键对应类型匹配。
    let s = unsafe {
        NSAttributedString::initWithString_attributes(
            NSAttributedString::alloc(),
            &ns_text,
            Some(&attrs),
        )
    };
    let natural = s.size();
    let y = rect.y + (rect.height - natural.height) * 0.5;
    let draw_rect = NSRect::new(
        NSPoint::new(rect.x, y),
        NSSize::new(rect.width, natural.height.ceil()),
    );
    s.drawInRect(draw_rect);
}

fn draw_close_icon(rect: Rect, color: &NSColor) {
    let cx = rect.x + rect.width * 0.5;
    let cy = rect.y + rect.height * 0.5;
    let half = 4.5;
    let path = NSBezierPath::bezierPath();
    path.moveToPoint(NSPoint::new(cx - half, cy - half));
    path.lineToPoint(NSPoint::new(cx + half, cy + half));
    path.moveToPoint(NSPoint::new(cx + half, cy - half));
    path.lineToPoint(NSPoint::new(cx - half, cy + half));
    color.setStroke();
    path.setLineWidth(1.5);
    path.stroke();
}

fn draw_drag_grip(tile: Rect, color: &NSColor) {
    let right_x = tile.x + tile.width - 18.0;
    let mid_y = tile.y + tile.height * 0.5;
    color.setFill();
    for col in 0..2 {
        for row in -1..=1 {
            let dot = NSRect::new(
                NSPoint::new(
                    right_x + f64::from(col) * 5.0 - 1.5,
                    mid_y + f64::from(row) * 5.0 - 1.5,
                ),
                NSSize::new(3.0, 3.0),
            );
            NSBezierPath::bezierPathWithOvalInRect(dot).fill();
        }
    }
}

fn color_rgb(hex: u32, alpha: f64) -> Retained<NSColor> {
    let r = f64::from((hex >> 16) & 0xFF) / 255.0;
    let g = f64::from((hex >> 8) & 0xFF) / 255.0;
    let b = f64::from(hex & 0xFF) / 255.0;
    NSColor::colorWithSRGBRed_green_blue_alpha(r, g, b, alpha)
}

fn load_icon_image(png: &[u8]) -> Option<Retained<NSImage>> {
    let data = NSData::with_bytes(png);
    NSImage::initWithData(NSImage::alloc(), &data)
}

fn compute_layout(content: &GuideContent) -> Layout {
    let inner_w = PANEL_WIDTH - PAD_X * 2.0;
    let mut y = PAD_TOP;

    let close_size = 28.0;
    let close_rect = Rect {
        x: PANEL_WIDTH - PAD_X - close_size + 4.0,
        y: y - 4.0,
        width: close_size,
        height: close_size,
    };
    let title_w = inner_w - close_size - 4.0;
    let title_h = measure_text_height(&content.title, title_w, 15.0, FontWeight::Semibold, 21.0);
    let title_rect = Rect {
        x: PAD_X,
        y,
        width: title_w,
        height: title_h,
    };
    y += title_h.max(22.0) + 14.0;

    let step_h = measure_text_height(
        &content.step_heading,
        inner_w,
        13.0,
        FontWeight::Medium,
        19.0,
    );
    let step_rect = Rect {
        x: PAD_X,
        y,
        width: inner_w,
        height: step_h,
    };
    y += step_h + 10.0;

    // 拖拽卡片
    let tile_pad_x = 12.0;
    let tile_pad_y = 10.0;
    let icon_side = 50.0;
    let grip_reserve = if content.drag_app_path.is_some() {
        26.0
    } else {
        0.0
    };
    let tile_text_w = (inner_w - tile_pad_x * 2.0 - icon_side - 10.0 - grip_reserve).max(80.0);
    let hint_h = measure_text_height(
        &content.drag_hint,
        tile_text_w,
        12.0,
        FontWeight::Regular,
        17.0,
    );
    let text_block_h = 19.0 + 2.0 + hint_h;
    let tile_h = text_block_h.max(icon_side) + tile_pad_y * 2.0;
    let tile_rect = Rect {
        x: PAD_X,
        y,
        width: inner_w,
        height: tile_h,
    };
    let icon_rect = Rect {
        x: tile_rect.x + tile_pad_x - 2.0,
        y: tile_rect.y + (tile_h - icon_side) * 0.5,
        width: icon_side,
        height: icon_side,
    };
    let text_top = tile_rect.y + (tile_h - text_block_h) * 0.5;
    let app_name_rect = Rect {
        x: icon_rect.x + icon_side + 10.0,
        y: text_top,
        width: tile_text_w,
        height: 19.0,
    };
    let drag_hint_rect = Rect {
        x: app_name_rect.x,
        y: text_top + 21.0,
        width: tile_text_w,
        height: hint_h,
    };
    y += tile_h + 10.0;

    let alt_h = measure_text_height(&content.alt_hint, inner_w, 12.0, FontWeight::Regular, 18.0);
    let alt_hint_rect = Rect {
        x: PAD_X,
        y,
        width: inner_w,
        height: alt_h,
    };
    y += alt_h + 12.0;

    let scope_h = measure_text_height(
        &content.scope_note,
        inner_w,
        12.0,
        FontWeight::Regular,
        18.0,
    );
    let scope_rect = Rect {
        x: PAD_X,
        y,
        width: inner_w,
        height: scope_h,
    };
    y += scope_h + 14.0;

    let warning_rect = content.warning.as_deref().map(|warning| {
        let h = measure_text_height(warning, inner_w, 12.0, FontWeight::Medium, 18.0);
        let rect = Rect {
            x: PAD_X,
            y,
            width: inner_w,
            height: h,
        };
        y += h + 12.0;
        rect
    });

    let primary_rect = Rect {
        x: PAD_X,
        y,
        width: inner_w,
        height: 36.0,
    };
    y += 36.0 + 8.0;

    let secondary_rect = content.secondary_recheck_label.as_ref().map(|_| {
        let rect = Rect {
            x: PAD_X,
            y,
            width: inner_w,
            height: 36.0,
        };
        y += 36.0 + 6.0;
        rect
    });

    let login_rect = Rect {
        x: PAD_X,
        y,
        width: inner_w,
        height: 32.0,
    };
    y += 32.0 + PAD_BOTTOM;

    Layout {
        total_height: y,
        title_rect,
        close_rect,
        step_rect,
        tile_rect,
        icon_rect,
        app_name_rect,
        drag_hint_rect,
        alt_hint_rect,
        scope_rect,
        warning_rect,
        primary_rect,
        secondary_rect,
        login_rect,
    }
}

type EventHandler = Box<dyn Fn(GuideEvent)>;

struct GuidePanel {
    panel: Retained<NSPanel>,
    view: Retained<SolenGuideView>,
    user_moved: Rc<Cell<bool>>,
}

thread_local! {
    static HANDLER: RefCell<Option<EventHandler>> = const { RefCell::new(None) };
    static PANEL: RefCell<Option<GuidePanel>> = const { RefCell::new(None) };
}

fn emit(event: GuideEvent) {
    HANDLER.with_borrow(|slot| {
        if let Some(handler) = slot.as_ref() {
            handler(event);
        }
    });
}

/// 登记原生悬浮窗的事件回调；在主线程调用。
pub fn set_guide_handler(handler: impl Fn(GuideEvent) + 'static) {
    let _mtm = MainThreadMarker::new().expect("只能在主线程登记悬浮窗事件回调");
    HANDLER.with_borrow_mut(|slot| *slot = Some(Box::new(handler)));
}

/// 打开或刷新「完全磁盘访问权限」原生悬浮窗（浮在系统设置之上、不抢焦点、自动贴靠系统设置窗口）。
pub fn show_guide(content: &GuideContent) {
    let mtm = MainThreadMarker::new().expect("只能在主线程打开悬浮窗");
    PANEL.with_borrow_mut(|slot| {
        let created = slot.is_none();
        let guide = slot.get_or_insert_with(|| create_panel(mtm, content.clone()));
        let was_visible = guide.panel.isVisible();
        let height = if created {
            guide.view.frame().size.height
        } else {
            guide.view.set_content(content.clone())
        };
        if !was_visible {
            guide.user_moved.set(false);
            position_panel(&guide.panel, height, mtm);
            guide.panel.orderFrontRegardless();
        } else {
            resize_preserving_top(&guide.panel, height);
            guide.panel.orderFrontRegardless();
        }
    });
}

/// 仅当悬浮窗当前可见时原地更新文案、主题配色与高度（绝不重新弹出已关闭的悬浮窗）。
pub fn update_guide(content: &GuideContent) {
    let _mtm = MainThreadMarker::new().expect("只能在主线程更新悬浮窗");
    PANEL.with_borrow(|slot| {
        let Some(guide) = slot.as_ref() else {
            return;
        };
        if !guide.panel.isVisible() {
            return;
        }
        let height = guide.view.set_content(content.clone());
        resize_preserving_top(&guide.panel, height);
    });
}

/// 若悬浮窗当前可见且用户尚未手动拖动过，重新尝试对齐系统设置窗口（系统设置刚启动或切页动画结束后调用）。
pub fn reposition_guide_beside_settings() {
    let mtm = MainThreadMarker::new().expect("只能在主线程重定位悬浮窗");
    PANEL.with_borrow(|slot| {
        let Some(guide) = slot.as_ref() else {
            return;
        };
        if !guide.panel.isVisible() || guide.user_moved.get() {
            return;
        }
        let height = guide.view.frame().size.height;
        position_panel(&guide.panel, height, mtm);
    });
}

/// 程序化关闭悬浮窗（不触发 [`GuideEvent::Closed`]）。
pub fn hide_guide() {
    let _mtm = MainThreadMarker::new().expect("只能在主线程隐藏悬浮窗");
    PANEL.with_borrow(|slot| {
        if let Some(guide) = slot.as_ref() {
            guide.panel.orderOut(None);
        }
    });
}

/// 悬浮窗当前是否可见。
pub fn is_guide_visible() -> bool {
    let _mtm = MainThreadMarker::new().expect("只能在主线程查询悬浮窗状态");
    PANEL.with_borrow(|slot| slot.as_ref().is_some_and(|guide| guide.panel.isVisible()))
}

/// 悬浮窗可见时返回其 macOS 窗口号（供单窗口截图或诊断定位）；不可见时返回 `None`。
pub fn guide_window_number() -> Option<isize> {
    let _mtm = MainThreadMarker::new().expect("只能在主线程查询悬浮窗窗口号");
    PANEL.with_borrow(|slot| {
        let guide = slot.as_ref()?;
        guide.panel.isVisible().then(|| guide.panel.windowNumber())
    })
}

fn create_panel(mtm: MainThreadMarker, content: GuideContent) -> GuidePanel {
    let user_moved = Rc::new(Cell::new(false));
    let view = SolenGuideView::new(mtm, content, user_moved.clone());
    let height = view.frame().size.height;
    let rect = NSRect::new(NSPoint::ZERO, NSSize::new(PANEL_WIDTH, height));
    let style = NSWindowStyleMask::Borderless.union(NSWindowStyleMask::NonactivatingPanel);
    let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
        mtm.alloc::<NSPanel>(),
        rect,
        style,
        NSBackingStoreType::Buffered,
        false,
    );
    panel.setFloatingPanel(true);
    panel.setLevel(FLOATING_WINDOW_LEVEL);
    panel.setBecomesKeyOnlyIfNeeded(true);
    panel.setHidesOnDeactivate(false);
    panel.setOpaque(false);
    panel.setBackgroundColor(Some(&NSColor::clearColor()));
    panel.setHasShadow(true);
    panel.setMovableByWindowBackground(false);
    panel.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            .union(NSWindowCollectionBehavior::FullScreenAuxiliary),
    );
    panel.setContentView(Some(&view));
    GuidePanel {
        panel,
        view,
        user_moved,
    }
}

fn resize_preserving_top(panel: &NSPanel, new_height: f64) {
    let current = panel.frame();
    if (current.size.height - new_height).abs() < 0.5 {
        return;
    }
    let top = current.origin.y + current.size.height;
    let next = NSRect::new(
        NSPoint::new(current.origin.x, top - new_height),
        NSSize::new(PANEL_WIDTH, new_height),
    );
    panel.setFrame_display(next, true);
}

fn position_panel(panel: &NSPanel, panel_height: f64, mtm: MainThreadMarker) {
    let screens = NSScreen::screens(mtm);
    let primary_height = screens
        .firstObject()
        .map(|s| s.frame().size.height)
        .unwrap_or(900.0);
    let settings_window = find_system_settings_window(primary_height);
    let target_screen_visible = screen_for_rect(settings_window, mtm).unwrap_or(Rect {
        x: 0.0,
        y: 0.0,
        width: 1440.0,
        height: 900.0,
    });
    let (x, y) = compute_panel_origin(
        (PANEL_WIDTH, panel_height),
        settings_window,
        target_screen_visible,
    );
    let frame = NSRect::new(NSPoint::new(x, y), NSSize::new(PANEL_WIDTH, panel_height));
    panel.setFrame_display(frame, true);
}

fn screen_for_rect(target: Option<Rect>, mtm: MainThreadMarker) -> Option<Rect> {
    let screens = NSScreen::screens(mtm);
    if let Some(win) = target {
        let cx = win.x + win.width * 0.5;
        let cy = win.y + win.height * 0.5;
        for index in 0..screens.count() {
            let screen = screens.objectAtIndex(index);
            let f = screen.frame();
            let frame = Rect {
                x: f.origin.x,
                y: f.origin.y,
                width: f.size.width,
                height: f.size.height,
            };
            if frame.contains(cx, cy) {
                let v = screen.visibleFrame();
                return Some(Rect {
                    x: v.origin.x,
                    y: v.origin.y,
                    width: v.size.width,
                    height: v.size.height,
                });
            }
        }
    }
    let fallback = NSScreen::mainScreen(mtm).or_else(|| screens.firstObject())?;
    let v = fallback.visibleFrame();
    Some(Rect {
        x: v.origin.x,
        y: v.origin.y,
        width: v.size.width,
        height: v.size.height,
    })
}

/// 经 `CGWindowListCopyWindowInfo` 查找正在显示的「系统设置」主窗口，返回 AppKit 坐标系矩形。
fn find_system_settings_window(primary_screen_height: f64) -> Option<Rect> {
    let bundle_id = NSString::from_str(SYSTEM_SETTINGS_BUNDLE_ID);
    let apps = NSRunningApplication::runningApplicationsWithBundleIdentifier(&bundle_id);
    let mut pids = Vec::with_capacity(apps.count());
    for index in 0..apps.count() {
        pids.push(apps.objectAtIndex(index).processIdentifier());
    }
    if pids.is_empty() {
        return None;
    }
    let options =
        CGWindowListOption::OptionOnScreenOnly.union(CGWindowListOption::ExcludeDesktopElements);
    let list = CGWindowListCopyWindowInfo(options, kCGNullWindowID)?;
    let count = list.count();
    for index in 0..count {
        // SAFETY: `index < list.count()`，且 `CGWindowListCopyWindowInfo` 返回的元素均为 `CFDictionaryRef`。
        let raw = unsafe { list.value_at_index(index) };
        if raw.is_null() {
            continue;
        }
        // SAFETY: `raw` 是由 `CGWindowListCopyWindowInfo` 保证有效的 `CFDictionary` 指针。
        let dict = unsafe { &*(raw as *const CFDictionary) };
        let pid_key = {
            // SAFETY: 读取 CoreGraphics 静态键 `kCGWindowOwnerPID`。
            unsafe { kCGWindowOwnerPID }
        };
        let Some(pid) = dict_i32(dict, pid_key) else {
            continue;
        };
        if !pids.contains(&pid) {
            continue;
        }
        let layer_key = {
            // SAFETY: 读取 CoreGraphics 静态键 `kCGWindowLayer`。
            unsafe { kCGWindowLayer }
        };
        if dict_i32(dict, layer_key) != Some(0) {
            continue;
        }
        let bounds_key = {
            // SAFETY: 读取 CoreGraphics 静态键 `kCGWindowBounds`。
            unsafe { kCGWindowBounds }
        };
        let Some(quartz) = dict_rect(dict, bounds_key) else {
            continue;
        };
        if quartz.width >= 300.0 && quartz.height >= 200.0 {
            return Some(quartz_to_appkit(quartz, primary_screen_height));
        }
    }
    None
}

fn dict_value(dict: &CFDictionary, key: &CFString) -> Option<*const c_void> {
    let key_ptr = std::ptr::from_ref(key).cast::<c_void>();
    // SAFETY: `dict` 与 `key_ptr` 均有效且符合 `CFDictionary` 键类型。
    let value = unsafe { dict.value(key_ptr) };
    (!value.is_null()).then_some(value)
}

fn dict_i32(dict: &CFDictionary, key: &CFString) -> Option<i32> {
    let raw = dict_value(dict, key)?;
    // SAFETY: `raw` 指向 CoreGraphics 窗口字典中的有效 CoreFoundation 对象。
    let cf = unsafe { &*(raw as *const CFType) };
    let num = cf.downcast_ref::<CFNumber>()?;
    let mut out: i32 = 0;
    let out_ptr = std::ptr::from_mut(&mut out).cast::<c_void>();
    // SAFETY: `out_ptr` 指向有效可写的 `i32`，与 `CFNumberType::SInt32Type` 匹配。
    let ok = unsafe { num.value(CFNumberType::SInt32Type, out_ptr) };
    ok.then_some(out)
}

fn dict_rect(dict: &CFDictionary, key: &CFString) -> Option<Rect> {
    let raw = dict_value(dict, key)?;
    // SAFETY: `raw` 指向 CoreGraphics 窗口字典中的有效 CoreFoundation 对象。
    let cf = unsafe { &*(raw as *const CFType) };
    let bounds_dict = cf.downcast_ref::<CFDictionary>()?;
    let mut rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(0.0, 0.0));
    // SAFETY: `bounds_dict` 是有效的 CoreGraphics 矩形表示字典，`&mut rect` 有效可写。
    let ok = unsafe {
        objc2_core_graphics::CGRectMakeWithDictionaryRepresentation(Some(bounds_dict), &mut rect)
    };
    ok.then_some(Rect {
        x: rect.origin.x,
        y: rect.origin.y,
        width: rect.size.width,
        height: rect.size.height,
    })
}

/// 将主应用窗口泊位至主屏幕右下角极边缘（仅保留 12×12 pt 可见角），使用 `orderFrontRegardless`
/// 且绝不调用 `makeKeyWindow` 或 `NSApp.activate`，实现 100% 零焦点抢占、零视野遮挡。
pub fn park_background_test_window() {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let Some(screen) = NSScreen::mainScreen(mtm).or_else(|| NSScreen::screens(mtm).firstObject())
    else {
        return;
    };
    let visible = screen.visibleFrame();
    let top_left = NSPoint::new(
        visible.origin.x + visible.size.width - 12.0,
        visible.origin.y + 12.0,
    );
    let app = objc2_app_kit::NSApplication::sharedApplication(mtm);
    let windows = app.windows();
    for idx in 0..windows.count() {
        let win = windows.objectAtIndex(idx);
        let w_frame = win.frame();
        if w_frame.size.width >= 300.0 && w_frame.size.height >= 300.0 {
            win.setFrameTopLeftPoint(top_left);
            win.setLevel(FLOATING_WINDOW_LEVEL);
            win.orderFrontRegardless();
        }
    }
}

unsafe extern "C" {
    static _dispatch_main_q: c_void;
    fn dispatch_async_f(
        queue: *const c_void,
        context: *mut c_void,
        work: unsafe extern "C" fn(*mut c_void),
    );
}

unsafe extern "C" fn flush_background_frame_trampoline(context: *mut c_void) {
    park_background_test_window();
    if let Some(mtm) = MainThreadMarker::new() {
        let app = objc2_app_kit::NSApplication::sharedApplication(mtm);
        let windows = app.windows();
        let target_cls = NSString::from_str("GPUIView");
        for idx in 0..windows.count() {
            let win = windows.objectAtIndex(idx);
            let w_frame = win.frame();
            if w_frame.size.width < 300.0 || w_frame.size.height < 300.0 {
                continue;
            }
            if let Some(content) = win.contentView() {
                let subs = content.subviews();
                for s_idx in 0..subs.count() {
                    let sub = subs.objectAtIndex(s_idx);
                    let sub_ptr: *const AnyObject = Retained::as_ptr(&sub).cast();
                    // SAFETY: `sub` 来自主线程当前有效 `NSView.subviews()`，发送无副作用只读 `className` 选择子返回有效 `NSString`。
                    let cls_name: Retained<NSString> = unsafe { msg_send![sub_ptr, className] };
                    if cls_name.isEqualToString(&target_cls) {
                        // SAFETY: `sub_ptr` 为主线程存活的 `GPUIView`（`NSView` 子类），读取其关联 `CALayer` 指针。
                        let layer: *mut AnyObject = unsafe { msg_send![sub_ptr, layer] };
                        if !layer.is_null() {
                            // SAFETY: 此时处于 GCD 主队列异步周期，GPUI `AppCell` 无任何外层借用；调用 `GPUIView` 已注册的 `displayLayer:` 同步提交当前帧。
                            let _: () = unsafe { msg_send![sub_ptr, displayLayer: layer] };
                        }
                    }
                }
            }
        }
    }
    // SAFETY: `context` 由 `flush_background_frame_then` 通过 `Box::into_raw` 构造且仅在此单次 GCD 回调中还原一次。
    let done = unsafe { Box::from_raw(context.cast::<Box<dyn FnOnce() + Send>>()) };
    done();
}

/// 在 GPUI 释放当前 `AppCell` 借用后的下一主队列周期同步驱动 `GPUIView` 提交最新 Metal 帧并触发完成回调，
/// 确保跨桌面空间或后台静默态下 `screencapture -l` 始终捕获到最新渲染帧。
pub fn flush_background_frame_then(done: impl FnOnce() + Send + 'static) {
    let boxed: Box<Box<dyn FnOnce() + Send>> = Box::new(Box::new(done));
    let raw = Box::into_raw(boxed).cast::<c_void>();
    // SAFETY: `_dispatch_main_q` 为 macOS `libSystem` 全局主队列静态符号，`raw` 为合法堆指针并移交 `flush_background_frame_trampoline` 消费。
    unsafe {
        dispatch_async_f(
            std::ptr::addr_of!(_dispatch_main_q),
            raw,
            flush_background_frame_trampoline,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: Rect = Rect {
        x: 0.0,
        y: 40.0,
        width: 1440.0,
        height: 835.0,
    };

    #[test]
    fn quartz_to_appkit_flips_y_around_primary_screen_height() {
        let converted = quartz_to_appkit(
            Rect {
                x: 150.0,
                y: 110.0,
                width: 720.0,
                height: 600.0,
            },
            900.0,
        );
        assert_eq!(
            converted,
            Rect {
                x: 150.0,
                y: 190.0,
                width: 720.0,
                height: 600.0,
            }
        );
    }

    #[test]
    fn panel_attaches_right_top_aligned_when_space_allows() {
        let sys = Rect {
            x: 150.0,
            y: 190.0,
            width: 720.0,
            height: 600.0,
        };
        let (x, y) = compute_panel_origin((340.0, 400.0), Some(sys), SCREEN);
        assert_eq!(x, 150.0 + 720.0 + SETTINGS_GAP);
        // 顶边与系统设置窗口顶边对齐（sys.y + sys.height = 790）
        assert_eq!(y + 400.0, sys.y + sys.height);
    }

    #[test]
    fn panel_flips_to_left_when_right_edge_overflows() {
        let sys = Rect {
            x: 680.0,
            y: 200.0,
            width: 720.0,
            height: 600.0,
        };
        let (x, y) = compute_panel_origin((340.0, 400.0), Some(sys), SCREEN);
        assert_eq!(x, 680.0 - SETTINGS_GAP - 340.0);
        assert_eq!(y + 400.0, sys.y + sys.height);
    }

    #[test]
    fn panel_falls_back_to_top_right_when_settings_missing_or_fullscreen() {
        let (x, y) = compute_panel_origin((340.0, 400.0), None, SCREEN);
        assert_eq!(x, SCREEN.x + SCREEN.width - 340.0 - FALLBACK_MARGIN);
        assert_eq!(y, SCREEN.y + SCREEN.height - 400.0 - FALLBACK_MARGIN);

        let wide = Rect {
            x: 40.0,
            y: 60.0,
            width: 1360.0,
            height: 780.0,
        };
        let (wx, wy) = compute_panel_origin((340.0, 400.0), Some(wide), SCREEN);
        assert_eq!(wx, SCREEN.x + SCREEN.width - 340.0 - FALLBACK_MARGIN);
        assert_eq!(wy, SCREEN.y + SCREEN.height - 400.0 - FALLBACK_MARGIN);
    }
}
