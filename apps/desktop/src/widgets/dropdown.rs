//! 通用浮动下拉菜单几何测量与自动翻转定位引擎：
//! - 通过 `anchor_probe` 在 GPUI `prepaint` 阶段无侵入记录触发器窗口坐标 `Bounds<Pixels>`；
//! - 根据触发器坐标与当前视口尺寸自动判定向下展开或向上翻转（`drop_up`），并对左右视口边缘保留 `>= 12px` 安全边距；
//! - 顶栏触发器固定向下展开，底栏或近底触发器在下方剩余空间不足且上方空间更充裕时自动向上翻转，杜绝窗口底边与父容器裁切。

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use gpui_kit::{AnyElement, Bounds, IntoElement as _, Pixels, SharedString, Styled, canvas, px};

/// 距离视口左右与底部的最小安全边距（逻辑像素）。
pub const DROPDOWN_EDGE_MARGIN: f32 = 12.0;
/// 浮动菜单卡片与触发器上下边缘的间距（逻辑像素）。
pub const DROPDOWN_TRIGGER_GAP: f32 = 6.0;

/// 触发器在坐标系中的矩形（逻辑像素）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DropdownRect {
    pub left: f32,
    pub top: f32,
    pub width: f32,
    pub height: f32,
}

impl DropdownRect {
    pub const fn new(left: f32, top: f32, width: f32, height: f32) -> Self {
        Self {
            left,
            top,
            width,
            height,
        }
    }

    pub fn from_bounds(bounds: Bounds<Pixels>) -> Self {
        Self {
            left: f32::from(bounds.origin.x),
            top: f32::from(bounds.origin.y),
            width: f32::from(bounds.size.width),
            height: f32::from(bounds.size.height),
        }
    }

    pub fn right(self) -> f32 {
        self.left + self.width
    }

    pub fn bottom(self) -> f32 {
        self.top + self.height
    }
}

/// 浮动下拉菜单相对于触发器的水平对齐方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropdownAlign {
    /// 与触发器左边缘对齐
    Start,
    /// 与触发器右边缘对齐
    End,
}

/// 计算得出的浮动下拉菜单绝对定位参数。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DropdownPlacement {
    pub left: f32,
    /// 向下展开时使用 `top` 锚定在触发器下沿
    pub top: Option<f32>,
    /// 向上翻转时使用 `bottom` 锚定在触发器上沿（不受实际条目高度误差影响）
    pub bottom: Option<f32>,
    pub width: f32,
    pub max_height: f32,
    pub drop_up: bool,
}

/// 存储各触发器最近一帧在窗口坐标系下的真实 `Bounds`。
#[derive(Clone, Default)]
pub struct AnchorStore {
    map: Rc<RefCell<HashMap<SharedString, DropdownRect>>>,
}

impl AnchorStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_bounds(&self, key: impl Into<SharedString>, bounds: Bounds<Pixels>) {
        let rect = DropdownRect::from_bounds(bounds);
        if rect.width > 0.0 && rect.height > 0.0 {
            self.map.borrow_mut().insert(key.into(), rect);
        }
    }

    pub fn get(&self, key: &str) -> Option<DropdownRect> {
        self.map.borrow().get(key).copied()
    }

    /// 读取触发器相对于指定容器根节点 `root_key` 的局部矩形及容器宽高（供全屏子视图覆层内定位使用）。
    pub fn get_local(&self, key: &str, root_key: &str) -> Option<(DropdownRect, (f32, f32))> {
        let guard = self.map.borrow();
        let target = *guard.get(key)?;
        let root = *guard.get(root_key)?;
        Some((
            DropdownRect::new(
                target.left - root.left,
                target.top - root.top,
                target.width,
                target.height,
            ),
            (root.width, root.height),
        ))
    }
}

/// 挂载在 `.relative()` 触发器容器内的零尺寸干扰测量探针，在 `prepaint` 阶段记录真实窗口坐标。
pub fn anchor_probe(anchors: &AnchorStore, key: impl Into<SharedString>) -> AnyElement {
    let store = anchors.clone();
    let key: SharedString = key.into();
    canvas(
        move |bounds, _, _| {
            store.record_bounds(key.clone(), bounds);
        },
        |_, (), _, _| {},
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
    .into_any_element()
}

/// 计算浮动下拉菜单的展开方向、水平防溢出夹紧位置与最大可用高度。
///
/// - `top_inset`：窗口顶栏保留高度（主窗口根浮层传 `TITLE_HEIGHT`，已在顶栏下方的局部容器传 `0.0`）。
/// - 当触发器不处于顶栏内、预估高度 `est_height` 超出下方可用空间且上方空间大于下方空间时，自动启用 `drop_up`。
pub fn compute_dropdown_placement(
    trigger: DropdownRect,
    viewport_width: f32,
    viewport_height: f32,
    menu_width: f32,
    est_height: f32,
    align: DropdownAlign,
    top_inset: f32,
) -> DropdownPlacement {
    let avail_w = (viewport_width - DROPDOWN_EDGE_MARGIN * 2.0).max(160.0);
    let width = menu_width.min(avail_w);
    let raw_left = match align {
        DropdownAlign::Start => trigger.left,
        DropdownAlign::End => trigger.right() - width,
    };
    let max_left = (viewport_width - width - DROPDOWN_EDGE_MARGIN).max(DROPDOWN_EDGE_MARGIN);
    let left = raw_left.clamp(DROPDOWN_EDGE_MARGIN, max_left);

    let in_title_bar = top_inset > 0.0 && trigger.top < top_inset + 2.0;
    let min_top = if in_title_bar {
        top_inset + 4.0
    } else if top_inset > 0.0 {
        top_inset + 10.0
    } else {
        DROPDOWN_EDGE_MARGIN
    };
    let space_below =
        (viewport_height - trigger.bottom() - DROPDOWN_TRIGGER_GAP - DROPDOWN_EDGE_MARGIN).max(0.0);
    let space_above = (trigger.top - DROPDOWN_TRIGGER_GAP - min_top).max(0.0);
    let drop_up = !in_title_bar && est_height > space_below && space_above > space_below;

    if drop_up {
        let bottom =
            (viewport_height - trigger.top + DROPDOWN_TRIGGER_GAP).max(DROPDOWN_EDGE_MARGIN);
        DropdownPlacement {
            left,
            top: None,
            bottom: Some(bottom),
            width,
            max_height: space_above.max(120.0),
            drop_up: true,
        }
    } else {
        let top = (trigger.bottom() + DROPDOWN_TRIGGER_GAP).max(min_top);
        DropdownPlacement {
            left,
            top: Some(top),
            bottom: None,
            width,
            max_height: space_below.max(120.0),
            drop_up: false,
        }
    }
}

/// 将计算出的 [`DropdownPlacement`] 应用到浮动菜单容器上。
pub fn apply_dropdown_placement<E: Styled>(mut el: E, placement: DropdownPlacement) -> E {
    el = el
        .absolute()
        .left(px(placement.left))
        .w(px(placement.width))
        .max_h(px(placement.max_height));
    if let Some(top) = placement.top {
        el = el.top(px(top));
    }
    if let Some(bottom) = placement.bottom {
        el = el.bottom(px(bottom));
    }
    el
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bottom_bar_trigger_flips_upward_without_clipping() {
        // 1440×900 窗口底栏右侧的 [媒体处理 | ▾] 按钮（y=840..876）
        let trigger = DropdownRect::new(1180.0, 840.0, 108.0, 36.0);
        let p = compute_dropdown_placement(
            trigger,
            1440.0,
            900.0,
            280.0,
            260.0,
            DropdownAlign::End,
            52.0,
        );
        assert!(p.drop_up, "底栏触发器下方仅剩 24px，必须自动向上翻转展开");
        assert_eq!(p.top, None);
        assert_eq!(p.bottom, Some(900.0 - 840.0 + DROPDOWN_TRIGGER_GAP));
        assert!(p.left >= DROPDOWN_EDGE_MARGIN);
        assert!(p.left + p.width <= 1440.0 - DROPDOWN_EDGE_MARGIN);
        assert!(p.max_height >= 700.0);
    }

    #[test]
    fn title_bar_trigger_always_opens_downward() {
        let trigger = DropdownRect::new(980.0, 11.0, 120.0, 30.0);
        let p = compute_dropdown_placement(
            trigger,
            1440.0,
            900.0,
            332.0,
            420.0,
            DropdownAlign::End,
            52.0,
        );
        assert!(!p.drop_up, "顶栏触发器始终向下展开");
        assert_eq!(p.top, Some(52.0 + 4.0));
        assert_eq!(p.bottom, None);
    }

    #[test]
    fn horizontal_edges_clamp_to_at_least_12px_margin() {
        let near_left = DropdownRect::new(4.0, 200.0, 80.0, 32.0);
        let p_left = compute_dropdown_placement(
            near_left,
            1000.0,
            800.0,
            260.0,
            200.0,
            DropdownAlign::Start,
            52.0,
        );
        assert_eq!(p_left.left, 12.0);

        let near_right = DropdownRect::new(930.0, 200.0, 66.0, 32.0);
        let p_right = compute_dropdown_placement(
            near_right,
            1000.0,
            800.0,
            260.0,
            200.0,
            DropdownAlign::Start,
            52.0,
        );
        assert_eq!(p_right.left, 1000.0 - 260.0 - 12.0);
    }

    #[test]
    fn mid_viewport_trigger_opens_down_when_fitting_and_flips_when_short() {
        let trigger = DropdownRect::new(500.0, 560.0, 180.0, 30.0);
        let fits = compute_dropdown_placement(
            trigger,
            1280.0,
            900.0,
            320.0,
            240.0,
            DropdownAlign::Start,
            52.0,
        );
        assert!(!fits.drop_up);
        assert_eq!(fits.top, Some(596.0));

        // 矮窗口（高 680）下同一位置下方空间不足 90px，自动向上翻转
        let tight = compute_dropdown_placement(
            trigger,
            1280.0,
            680.0,
            320.0,
            240.0,
            DropdownAlign::Start,
            52.0,
        );
        assert!(tight.drop_up);
        assert_eq!(tight.bottom, Some(680.0 - 560.0 + 6.0));
    }
}
