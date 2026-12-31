//! 契约图片的受控代理内存图集、真 LRU + 视口活跃键保护与程序化几何封面占位。
//!
//! 界面层绝不直接请求任何远端图片 URL 或直接读盘，统一调用服务层 `fetch_contract_image`
//! （公网 `http://` / `https://` 走无凭据 SSRF 防护持久连接池代理；`cache://` 严格限定在所属插件自身 `cache/` 沙箱内）；
//! 明确区分 `Loading`（加载中）、`Ready`（就绪）与 `Failed`（失败）三态，严禁在加载中误显「暂无封面」，
//! 并以双帧在屏活跃键保护从数学上根绝封面淘汰闪烁死循环。

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use gpui_kit::{
    Div, FontWeight, Hsla, ObjectFit, ParentElement as _, PathBuilder, RenderImage, Styled as _,
    StyledImage as _, Window, canvas, div, img, linear_color_stop, linear_gradient, point, px, rgb,
};
use solen_app::plugin::ImageAspect;

use crate::{theme, widgets};

/// 内存图集最多保留的已解码缩略图张数（真 LRU + 在屏活跃键保护，超出时按最久未用淘汰并从窗口纹理集释放）。
const MAX_DECODED_IMAGES: usize = 512;
/// 缩略图解码后的最大单边像素上限，避免多图列表占用过多显存。
const MAX_THUMB_DIMENSION: u32 = 420;
/// 同时在途的图片代理请求上限（支持高速滚动与多列海报墙并行加载）。
const MAX_IN_FLIGHT_FETCHES: usize = 16;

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

/// 对外暴露的受控图片加载槽位三态（严格区分加载中骨架与失败艺术占位）。
#[derive(Clone)]
pub enum ImageSlotState {
    Loading,
    Ready(Arc<RenderImage>),
    Failed,
}

/// 临时网络抖动导致图片拉取失败后的冷却重试间隔。
const FAILED_RETRY_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(15);

#[derive(Clone)]
enum CachedSlot {
    Loading,
    Ready(Arc<RenderImage>),
    Failed(std::time::Instant),
}

/// 受控契约图片的缓存与拉取键（公网 URL 全局共享，`cache://` 按 `(plugin_id, account_id)` 隔离，`icon://manifest` 按 `plugin_id` 隔离）。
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

/// 受控契约图片的真 LRU 解码缓存（带双帧在屏活跃键驱逐保护与「帧间 LIFO / 帧内 FIFO」视口优先调度）。
#[derive(Default)]
pub struct ContractImageCache {
    slots: HashMap<ImageFetchKey, CachedSlot>,
    last_used: HashMap<ImageFetchKey, u64>,
    access_seq: u64,
    frame_seq: u64,
    frame_order: u64,
    active_frame: HashSet<ImageFetchKey>,
    prev_frame: HashSet<ImageFetchKey>,
    /// 待拉取队列：`key -> (最近在屏帧号, 帧内出现顺序)`，确保新滚入的屏幕优先于旧屏，且同屏从左上到右下顺序出图。
    queued: HashMap<ImageFetchKey, (u64, u64)>,
    in_flight: usize,
    evicted: Vec<Arc<RenderImage>>,
}

impl ContractImageCache {
    /// 每帧渲染前轮转双帧在屏保护集合并递增帧号（保护当前帧与上一帧所有可见图片永不被淘汰）。
    pub fn begin_render_frame(&mut self) {
        self.prev_frame = std::mem::take(&mut self.active_frame);
        self.frame_seq = self.frame_seq.wrapping_add(1);
        self.frame_order = 0;
    }

    fn next_seq(&mut self) -> u64 {
        self.access_seq = self.access_seq.wrapping_add(1);
        self.access_seq
    }

    /// 查询指定公网图片的完整三态（`Ready` / `Loading` / `Failed`）；尚未缓存时入队并返回 `Loading`。
    pub fn query_or_queue(&mut self, url: &str) -> ImageSlotState {
        self.query_or_queue_for_plugin(None, None, url)
    }

    /// 查询指定契约图片的完整三态并标记为本帧视口活跃键（命中 `Ready` 时刷新 LRU 序，待拉取项提升至视口优先端）。
    pub fn query_or_queue_for_plugin(
        &mut self,
        plugin_id: Option<&str>,
        account_id: Option<&str>,
        url: &str,
    ) -> ImageSlotState {
        let key = ImageFetchKey::new(plugin_id, account_id, url);
        self.active_frame.insert(key.clone());
        match self.slots.get(&key) {
            Some(CachedSlot::Ready(image)) => {
                let image = image.clone();
                let seq = self.next_seq();
                self.last_used.insert(key, seq);
                ImageSlotState::Ready(image)
            }
            Some(CachedSlot::Loading) => ImageSlotState::Loading,
            Some(CachedSlot::Failed(failed_at)) if failed_at.elapsed() < FAILED_RETRY_COOLDOWN => {
                ImageSlotState::Failed
            }
            Some(CachedSlot::Failed(_)) | None => {
                self.slots.remove(&key);
                let order = self.frame_order;
                self.frame_order = self.frame_order.wrapping_add(1);
                let frame = self.frame_seq;
                self.queued
                    .entry(key)
                    .and_modify(|slot| {
                        if slot.0 != frame {
                            *slot = (frame, order);
                        }
                    })
                    .or_insert((frame, order));
                ImageSlotState::Loading
            }
        }
    }

    /// 查询指定公网图片（兼容旧调用方：仅在 `Ready` 时返回 `Some`）。
    pub fn get_or_queue(&mut self, url: &str) -> Option<Arc<RenderImage>> {
        match self.query_or_queue(url) {
            ImageSlotState::Ready(img) => Some(img),
            ImageSlotState::Loading | ImageSlotState::Failed => None,
        }
    }

    /// 查询指定契约图片（兼容旧调用方：仅在 `Ready` 时返回 `Some`）。
    pub fn get_or_queue_for_plugin(
        &mut self,
        plugin_id: Option<&str>,
        account_id: Option<&str>,
        url: &str,
    ) -> Option<Arc<RenderImage>> {
        match self.query_or_queue_for_plugin(plugin_id, account_id, url) {
            ImageSlotState::Ready(img) => Some(img),
            ImageSlotState::Loading | ImageSlotState::Failed => None,
        }
    }

    /// 取出本帧待发起后台拉取的键批次（帧间 LIFO 优先最新视口、帧内 FIFO 从左上角首排顺序出图）。
    pub fn take_pending_batch(&mut self) -> Vec<ImageFetchKey> {
        let available = MAX_IN_FLIGHT_FETCHES.saturating_sub(self.in_flight);
        if available == 0 || self.queued.is_empty() {
            return Vec::new();
        }
        let mut ranked: Vec<(u64, u64, ImageFetchKey)> = self
            .queued
            .iter()
            .map(|(k, &(f, o))| (f, o, k.clone()))
            .collect();
        ranked.sort_by_key(|(f, o, _)| (Reverse(*f), *o));

        let mut batch = Vec::with_capacity(available.min(ranked.len()));
        for (_, _, key) in ranked {
            if batch.len() >= available {
                break;
            }
            self.queued.remove(&key);
            if matches!(
                self.slots.get(&key),
                Some(CachedSlot::Ready(_) | CachedSlot::Loading)
            ) {
                continue;
            }
            self.slots.insert(key.clone(), CachedSlot::Loading);
            self.in_flight += 1;
            batch.push(key);
        }
        batch
    }

    /// 写入一张后台拉取并解码完成的结果，按真 LRU 淘汰非在屏旧纹理。
    pub fn finish(&mut self, key: ImageFetchKey, decoded: Option<Arc<RenderImage>>) {
        self.in_flight = self.in_flight.saturating_sub(1);
        match decoded {
            Some(image) => {
                let seq = self.next_seq();
                self.last_used.insert(key.clone(), seq);
                self.slots.insert(key, CachedSlot::Ready(image));
                self.evict_lru_if_needed();
            }
            None => {
                self.last_used.remove(&key);
                self.slots
                    .insert(key, CachedSlot::Failed(std::time::Instant::now()));
            }
        }
    }

    fn evict_lru_if_needed(&mut self) {
        let mut ready_count = self
            .slots
            .values()
            .filter(|s| matches!(s, CachedSlot::Ready(_)))
            .count();
        while ready_count > MAX_DECODED_IMAGES {
            // 从最久未使用的 Ready 键中挑选一个不在双帧在屏保护集合里的条目淘汰
            let victim = self
                .slots
                .iter()
                .filter(|(k, v)| {
                    matches!(v, CachedSlot::Ready(_))
                        && !self.active_frame.contains(*k)
                        && !self.prev_frame.contains(*k)
                })
                .min_by_key(|(k, _)| self.last_used.get(*k).copied().unwrap_or(0))
                .map(|(k, _)| k.clone());
            let Some(oldest) = victim else {
                // 若全部已解码图片都在当前视口保护范围内，暂时保留弹性容量，绝不触发在屏驱逐闪烁
                break;
            };
            self.last_used.remove(&oldest);
            if let Some(CachedSlot::Ready(old_img)) = self.slots.remove(&oldest) {
                self.evicted.push(old_img);
            }
            ready_count = ready_count.saturating_sub(1);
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

    fn dummy_image() -> Arc<RenderImage> {
        let img = image::RgbaImage::from_pixel(1, 1, image::Rgba([0, 0, 0, 255]));
        Arc::new(RenderImage::new([image::Frame::new(img)]))
    }

    #[test]
    fn place_glyph_code_extracts_generic_initials_without_plugin_special_cases() {
        assert_eq!(place_glyph_code("GitHub"), "GH");
        assert_eq!(place_glyph_code("WebDAV / OpenList"), "WD");
        assert_eq!(place_glyph_code("Hugging Face"), "HF");
        assert_eq!(place_glyph_code("S3 Bucket"), "S3");
        assert_eq!(place_glyph_code("telegram"), "TE");
        assert_eq!(place_glyph_code("家里的存储"), "家");
    }

    #[test]
    fn image_cache_lifo_priority_and_viewport_protection_prevent_thrashing() {
        let mut cache = ContractImageCache::default();
        // 帧 1 入队旧屏封面
        cache.begin_render_frame();
        assert!(matches!(
            cache.query_or_queue("https://cdn.example.org/old-frame.jpg"),
            ImageSlotState::Loading
        ));
        // 帧 2（滚入新屏）先后入队首排第 1 张与第 2 张：新帧优先于旧帧，且同帧内按左上到右下 FIFO 顺序出队
        cache.begin_render_frame();
        assert!(matches!(
            cache.query_or_queue("https://cdn.example.org/new-first.jpg"),
            ImageSlotState::Loading
        ));
        assert!(matches!(
            cache.query_or_queue("https://cdn.example.org/new-second.jpg"),
            ImageSlotState::Loading
        ));
        let batch = cache.take_pending_batch();
        assert_eq!(batch.len(), 3);
        assert_eq!(batch[0].url, "https://cdn.example.org/new-first.jpg");
        assert_eq!(batch[1].url, "https://cdn.example.org/new-second.jpg");
        assert_eq!(batch[2].url, "https://cdn.example.org/old-frame.jpg");
        cache.finish(batch[0].clone(), Some(dummy_image()));
        cache.finish(batch[1].clone(), Some(dummy_image()));
        cache.finish(batch[2].clone(), None);
        assert!(matches!(
            cache.query_or_queue("https://cdn.example.org/new-first.jpg"),
            ImageSlotState::Ready(_)
        ));
        assert!(matches!(
            cache.query_or_queue("https://cdn.example.org/old-frame.jpg"),
            ImageSlotState::Failed
        ));

        // 超过 MAX_DECODED_IMAGES 时，双帧在屏活跃键永不被淘汰
        cache.begin_render_frame();
        let protected_url = "https://cdn.example.org/protected-on-screen.jpg";
        let _ = cache.query_or_queue(protected_url);
        let p_batch = cache.take_pending_batch();
        cache.finish(p_batch[0].clone(), Some(dummy_image()));
        cache.begin_render_frame();
        assert!(matches!(
            cache.query_or_queue(protected_url),
            ImageSlotState::Ready(_)
        ));

        for idx in 0..(MAX_DECODED_IMAGES + 32) {
            let url = format!("https://cdn.example.org/bulk-{idx}.jpg");
            let key = ImageFetchKey::new(None, None, &url);
            cache.in_flight += 1;
            cache.finish(key, Some(dummy_image()));
        }
        assert!(matches!(
            cache.query_or_queue(protected_url),
            ImageSlotState::Ready(_)
        ));
    }
}
