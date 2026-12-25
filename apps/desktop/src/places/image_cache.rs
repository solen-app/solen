//! 契约图片的受控代理内存图集与程序化几何封面占位。
//!
//! 界面层绝不直接请求任何远端图片 URL 或直接读盘，统一调用服务层 `fetch_contract_image`
//! （`https://` 走无凭据 SSRF 防护代理；`cache://` 严格限定在所属插件自身 `cache/` 沙箱内）；
//! 加载中、无图或解码失败时渲染与双主题协调的克制程序化色板封面，消除白块闪烁与破损图标。

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use gpui_kit::{
    Div, FontWeight, Hsla, ObjectFit, ParentElement as _, PathBuilder, RenderImage, Styled as _,
    StyledImage as _, Window, canvas, div, img, linear_color_stop, linear_gradient, point, px, rgb,
};
use solen_app::plugin::ImageAspect;

use crate::{theme, widgets};

/// 内存图集最多保留的已解码缩略图张数（超出时按 FIFO/LRU 淘汰并从窗口纹理集释放）。
const MAX_DECODED_IMAGES: usize = 96;
/// 缩略图解码后的最大单边像素上限，避免多图列表占用过多显存。
const MAX_THUMB_DIMENSION: u32 = 420;
/// 同时在途的图片代理请求上限。
const MAX_IN_FLIGHT_FETCHES: usize = 6;

/// 与设计稿 `native-scenes.js` 一致的 8 组低饱和克制双色板 `(深底色, 点缀高光色)`。
const ART_PALETTES: [(u32, u32); 8] = [
    (0x1D2B3A, 0xD39A62),
    (0x2A1D33, 0xD77A61),
    (0x13302C, 0xA6CFA9),
    (0x332414, 0xE5B45E),
    (0x1B2440, 0x86ABE9),
    (0x2E1A1A, 0xE8907C),
    (0x22282D, 0xC9CED3),
    (0x2B2236, 0xB9A0E2),
];

#[derive(Clone)]
enum CachedSlot {
    Loading,
    Ready(Arc<RenderImage>),
    Failed,
}

/// 受控契约图片的缓存与拉取键（`https://` 全局共享，`cache://` 按 `(plugin_id, account_id)` 隔离，`icon://manifest` 按 `plugin_id` 隔离）。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ImageFetchKey {
    pub plugin_id: Option<String>,
    pub account_id: Option<String>,
    pub url: String,
}

impl ImageFetchKey {
    pub fn new(plugin_id: Option<&str>, account_id: Option<&str>, url: &str) -> Self {
        let is_cache = url.starts_with(solen_app::plugin::PLUGIN_CACHE_IMAGE_PREFIX);
        let is_icon = url == solen_app::plugin::PLUGIN_MANIFEST_ICON_URI;
        Self {
            plugin_id: (is_cache || is_icon)
                .then(|| plugin_id.map(str::to_owned))
                .flatten(),
            account_id: is_cache.then(|| account_id.map(str::to_owned)).flatten(),
            url: url.to_owned(),
        }
    }
}

/// 受控契约图片的内存解码缓存。
#[derive(Default)]
pub struct ContractImageCache {
    slots: HashMap<ImageFetchKey, CachedSlot>,
    order: VecDeque<ImageFetchKey>,
    queued: HashSet<ImageFetchKey>,
    in_flight: usize,
    evicted: Vec<Arc<RenderImage>>,
}

impl ContractImageCache {
    /// 查询指定 HTTPS 图片；若尚未加载则登记到待拉取队列并返回 `None`。
    pub fn get_or_queue(&mut self, url: &str) -> Option<Arc<RenderImage>> {
        self.get_or_queue_for_plugin(None, None, url)
    }

    /// 查询指定契约图片（支持 `https://`、`icon://manifest` 与按账号隔离的插件沙箱 `cache://` 相对路径）。
    pub fn get_or_queue_for_plugin(
        &mut self,
        plugin_id: Option<&str>,
        account_id: Option<&str>,
        url: &str,
    ) -> Option<Arc<RenderImage>> {
        let key = ImageFetchKey::new(plugin_id, account_id, url);
        match self.slots.get(&key) {
            Some(CachedSlot::Ready(image)) => Some(image.clone()),
            Some(CachedSlot::Loading | CachedSlot::Failed) => None,
            None => {
                self.queued.insert(key);
                None
            }
        }
    }

    /// 取出本帧待发起后台拉取的键批次（受并发上限约束），并将其状态标为 `Loading`。
    pub fn take_pending_batch(&mut self) -> Vec<ImageFetchKey> {
        let available = MAX_IN_FLIGHT_FETCHES.saturating_sub(self.in_flight);
        if available == 0 || self.queued.is_empty() {
            return Vec::new();
        }
        let batch: Vec<ImageFetchKey> = self.queued.iter().take(available).cloned().collect();
        for key in &batch {
            self.queued.remove(key);
            self.slots.insert(key.clone(), CachedSlot::Loading);
            self.in_flight += 1;
        }
        batch
    }

    /// 写入一张后台拉取并解码完成的结果。
    pub fn finish(&mut self, key: ImageFetchKey, decoded: Option<Arc<RenderImage>>) {
        self.in_flight = self.in_flight.saturating_sub(1);
        match decoded {
            Some(image) => {
                if self.order.len() >= MAX_DECODED_IMAGES
                    && let Some(oldest) = self.order.pop_front()
                    && let Some(CachedSlot::Ready(old_img)) = self.slots.remove(&oldest)
                {
                    self.evicted.push(old_img);
                }
                self.order.retain(|k| k != &key);
                self.order.push_back(key.clone());
                self.slots.insert(key, CachedSlot::Ready(image));
            }
            None => {
                self.slots.insert(key, CachedSlot::Failed);
            }
        }
    }

    /// 在拥有 `Window` 上下文时释放已淘汰的 GPU 纹理。
    pub fn flush_evicted(&mut self, window: &mut Window) {
        for image in self.evicted.drain(..) {
            let _ = window.drop_image(image);
        }
    }
}

/// 在后台线程池解码光栅图片字节、按上限缩略并转为 GPUI 所需的 BGRA `RenderImage`。
pub fn decode_proxied_image(bytes: &[u8]) -> Option<Arc<RenderImage>> {
    let dynamic = image::load_from_memory(bytes).ok()?;
    let (w, h) = (dynamic.width(), dynamic.height());
    if w == 0 || h == 0 {
        return None;
    }
    let resized = if w > MAX_THUMB_DIMENSION || h > MAX_THUMB_DIMENSION {
        dynamic.thumbnail(MAX_THUMB_DIMENSION, MAX_THUMB_DIMENSION)
    } else {
        dynamic
    };
    let mut rgba = resized.into_rgba8();
    for pixel in rgba.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    Some(Arc::new(RenderImage::new([image::Frame::new(rgba)])))
}

fn fnv1a_hash(seed: &str) -> u32 {
    let mut h: u32 = 2_166_136_261;
    for b in seed.as_bytes() {
        h ^= u32::from(*b);
        h = h.wrapping_mul(16_777_619);
    }
    h
}

fn first_grapheme_upper(text: &str) -> String {
    text.trim()
        .chars()
        .find(|c| !c.is_whitespace())
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "•".to_owned())
}

/// 返回插件紧凑轨道使用的短标文本：优先使用清单声明的 `badge`，未声明时回退通用双字符提取。
pub fn plugin_badge_code(badge: Option<&str>, name: &str) -> String {
    if let Some(custom) = badge.map(str::trim).filter(|s| !s.is_empty()) {
        return custom.to_owned();
    }
    place_glyph_code(name)
}

/// 生成位置左栏与来源行使用的通用双字符等宽徽标文本（纯通用字母/词首提取，不含任何特定插件名分支）。
pub fn place_glyph_code(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return "PL".to_owned();
    }
    // 1. 优先提取驼峰/大写字母或数字组合（如 "GitHub" -> "GH", "WebDAV" -> "WD", "OpenList" -> "OL", "S3" -> "S3"）
    let uppers: String = trimmed
        .chars()
        .filter(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        .take(2)
        .collect();
    if uppers.len() == 2 {
        return uppers;
    }
    // 2. 多词名称取前两个词的首个 ASCII 字母数字（如 "hugging face" -> "HF"）
    let word_initials: String = trimmed
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .filter_map(|w| w.chars().find(|c| c.is_ascii_alphanumeric()))
        .take(2)
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if word_initials.len() == 2 {
        return word_initials;
    }
    // 3. 单词取前两个 ASCII 字母数字大写
    let ascii: String = trimmed
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(2)
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if ascii.len() == 2 {
        return ascii;
    }
    first_grapheme_upper(trimmed)
}

/// 渲染 `22×22` 位置左栏等宽双字母徽标（对应设计稿 `.glyph`）。
pub fn render_glyph(label: &str) -> Div {
    let code = place_glyph_code(label);
    widgets::mono(div())
        .w(px(22.))
        .h(px(22.))
        .rounded(px(6.))
        .border_1()
        .border_color(theme::outline())
        .bg(theme::wash())
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(9.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme::ink())
        .child(code)
}

/// 渲染圆形频道/挂载点头像（优先展示已解码图片，加载中或无图时渲染低饱和色板首字徽章）。
pub fn render_circle_avatar(
    image: Option<Arc<RenderImage>>,
    seed: &str,
    title: &str,
    size: f32,
) -> Div {
    let frame = div()
        .w(px(size))
        .h(px(size))
        .flex_none()
        .rounded_full()
        .overflow_hidden()
        .border_1()
        .border_color(theme::alpha(theme::ink(), 0.14));

    if let Some(decoded) = image {
        return frame.child(
            img(decoded)
                .size_full()
                .rounded_full()
                .object_fit(ObjectFit::Cover),
        );
    }

    let h = fnv1a_hash(if seed.is_empty() { title } else { seed });
    let (c1_hex, c2_hex) = ART_PALETTES[(h as usize) % ART_PALETTES.len()];
    let c1: Hsla = rgb(c1_hex).into();
    let c2: Hsla = rgb(c2_hex).into();
    let initial = first_grapheme_upper(if title.is_empty() { seed } else { title });
    let font_size = (size * 0.38).clamp(11., 16.);

    frame
        .bg(c1)
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(font_size))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(c2)
        .child(initial)
}

/// 渲染带受控图片缓存与程序化几何封面回退的固定尺寸缩略图/封面框。
pub fn render_artwork(
    image: Option<Arc<RenderImage>>,
    seed: &str,
    title: &str,
    aspect: ImageAspect,
    width: f32,
    height: f32,
    radius: f32,
) -> Div {
    let frame = div()
        .w(px(width))
        .h(px(height))
        .flex_none()
        .rounded(px(radius))
        .overflow_hidden()
        .border_1()
        .border_color(theme::alpha(theme::ink(), 0.10));

    if let Some(decoded) = image {
        return frame.child(
            img(decoded)
                .size_full()
                .rounded(px(radius))
                .object_fit(ObjectFit::Cover),
        );
    }

    let h = fnv1a_hash(if seed.is_empty() { title } else { seed });
    let (c1_hex, c2_hex) = ART_PALETTES[(h as usize) % ART_PALETTES.len()];
    let c1: Hsla = rgb(c1_hex).into();
    let c2: Hsla = rgb(c2_hex).into();
    let dark: Hsla = rgb(0x0B0908).into();
    let initial = first_grapheme_upper(if title.is_empty() { seed } else { title });

    if aspect == ImageAspect::Icon {
        let ring_size = (width.min(height) * 0.68).max(16.);
        let font_size = (width.min(height) * 0.36).clamp(11., 20.);
        return frame.bg(c1).flex().items_center().justify_center().child(
            div()
                .w(px(ring_size))
                .h(px(ring_size))
                .rounded_full()
                .border_1()
                .border_color(theme::alpha(c2, 0.78))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(font_size))
                .font_weight(FontWeight::BOLD)
                .text_color(c2)
                .child(initial),
        );
    }

    let sun_x_ratio = 0.28 + f32::from((h % 5) as u8) * 0.11;
    let sun_y_ratio = 0.30 + f32::from(((h >> 3) % 3) as u8) * 0.08;
    let sun_r_ratio = 0.18 + f32::from(((h >> 5) % 3) as u8) * 0.04;
    let phase_shift = f32::from((h % 97) as u8);
    let ridge_color = theme::alpha(c1, 0.88);
    let sun_color = theme::alpha(c2, 0.76);
    let show_poster_label =
        aspect == ImageAspect::Poster && width >= 96. && !title.trim().is_empty();
    let poster_title: String = title.trim().chars().take(8).collect();

    frame
        .relative()
        .bg(linear_gradient(
            180.,
            linear_color_stop(theme::alpha(c1, 0.72), 0.),
            linear_color_stop(dark, 1.),
        ))
        .child(
            canvas(
                |_, _, _| {},
                move |bounds, _, window, _| {
                    let w = f32::from(bounds.size.width);
                    let bh = f32::from(bounds.size.height);
                    if w <= 2. || bh <= 2. {
                        return;
                    }
                    let ox = f32::from(bounds.origin.x);
                    let oy = f32::from(bounds.origin.y);

                    // 绘制柔和几何天体圆盘
                    let cx = ox + w * sun_x_ratio;
                    let cy = oy + bh * sun_y_ratio;
                    let r = (w.min(bh) * sun_r_ratio).max(4.);
                    let mut disc_builder = PathBuilder::fill();
                    let steps = 24usize;
                    for i in 0..=steps {
                        let angle = (i as f32 / steps as f32) * std::f32::consts::TAU;
                        let pt = point(px(cx + angle.cos() * r), px(cy + angle.sin() * r));
                        if i == 0 {
                            disc_builder.move_to(pt);
                        } else {
                            disc_builder.line_to(pt);
                        }
                    }
                    disc_builder.close();
                    if let Ok(path) = disc_builder.build() {
                        window.paint_path(path, sun_color);
                    }

                    // 绘制底部远景剪影层
                    let mut ridge = PathBuilder::fill();
                    ridge.move_to(point(px(ox), px(oy + bh)));
                    for step in 0..=6 {
                        let t = step as f32 / 6.;
                        let x = ox + w * t;
                        let wave = ((t * 5.1 + phase_shift * 0.05).sin().abs()) * (bh * 0.12);
                        let y = oy + bh * 0.72 - wave;
                        ridge.line_to(point(px(x), px(y)));
                    }
                    ridge.line_to(point(px(ox + w), px(oy + bh)));
                    ridge.close();
                    if let Ok(path) = ridge.build() {
                        window.paint_path(path, ridge_color);
                    }
                },
            )
            .size_full(),
        )
        .children(show_poster_label.then(|| {
            div()
                .absolute()
                .left(px(10.))
                .right(px(10.))
                .bottom(px(10.))
                .text_size(px(13.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(0xF6EFE6))
                .truncate()
                .child(poster_title)
        }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn place_glyph_code_extracts_generic_initials_without_plugin_special_cases() {
        assert_eq!(place_glyph_code("GitHub"), "GH");
        assert_eq!(place_glyph_code("WebDAV / OpenList"), "WD");
        assert_eq!(place_glyph_code("Hugging Face"), "HF");
        assert_eq!(place_glyph_code("S3 Bucket"), "S3");
        assert_eq!(place_glyph_code("telegram"), "TE");
        assert_eq!(place_glyph_code("家里的存储"), "家");
    }
}
