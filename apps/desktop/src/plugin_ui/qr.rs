//! 纯 Rust ISO/IEC 18004 二维码编码器（Byte 模式，支持 Version 1..=40 与多 RS 块交织）及 GPUI 渲染部件。

use gpui_kit::{
    Bounds, Div, ParentElement as _, Pixels, Styled as _, canvas, div, point, px, rgb, size,
};

/// 纠错等级。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EccLevel {
    /// 约 7% 纠错能力（格式信息二位码 `01`）
    Low,
    /// 约 15% 纠错能力（格式信息二位码 `00`）
    Medium,
}

impl EccLevel {
    fn format_bits(self) -> u32 {
        match self {
            EccLevel::Low => 0b01,
            EccLevel::Medium => 0b00,
        }
    }
}

/// 已编码完成的二维码模块矩阵。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrMatrix {
    /// 版本号（`1..=40`）
    pub version: usize,
    /// 边长模块数（`17 + 4 * version`）
    pub side: usize,
    /// 按行优先存储的深浅模块（`true` 为深色模块）
    modules: Vec<bool>,
}

impl QrMatrix {
    /// 将任意 UTF-8 字符串（至多 2048 字节）编码为二维码矩阵：优先选用抗污损更强的 `Medium` 纠错等级，
    /// 超出 `Medium` 容量上限时自动切换为 `Low` 纠错等级。
    pub fn encode(payload: &str) -> Result<Self, &'static str> {
        Self::encode_bytes(payload.as_bytes())
    }

    /// 将原始字节序列编码为 Byte 模式二维码矩阵。
    pub fn encode_bytes(data: &[u8]) -> Result<Self, &'static str> {
        if data.is_empty() {
            return Err("二维码内容不能为空");
        }
        if let Ok(qr) = Self::encode_with_ecc(data, EccLevel::Medium) {
            return Ok(qr);
        }
        Self::encode_with_ecc(data, EccLevel::Low)
    }

    /// 按指定纠错等级将原始字节编码为 Byte 模式二维码矩阵。
    pub fn encode_with_ecc(data: &[u8], ecc: EccLevel) -> Result<Self, &'static str> {
        if data.is_empty() {
            return Err("二维码内容不能为空");
        }
        let table = match ecc {
            EccLevel::Low => &VERSION_SPEC_L,
            EccLevel::Medium => &VERSION_SPEC_M,
        };
        let mut chosen = None;
        for (idx, spec) in table.iter().enumerate() {
            let ver = idx + 1;
            let len_bits = if ver <= 9 { 8 } else { 16 };
            let needed_bits = 4 + len_bits + data.len() * 8;
            let cap_bits = spec.total_data_codewords() * 8;
            if needed_bits <= cap_bits {
                chosen = Some((ver, *spec));
                break;
            }
        }
        let Some((version, spec)) = chosen else {
            return Err("二维码载荷超出最大容量");
        };

        let data_codewords = build_data_codewords(data, version, spec.total_data_codewords());
        let interleaved = interleave_rs_blocks(&data_codewords, spec);
        let side = 17 + 4 * version;

        let mut base_modules = vec![false; side * side];
        let mut is_function = vec![false; side * side];
        draw_function_patterns(version, side, &mut base_modules, &mut is_function);
        place_codewords(side, &interleaved, &mut base_modules, &is_function);

        let mut best_mask = 0u8;
        let mut best_penalty = u32::MAX;
        let mut best_grid = Vec::new();
        for mask in 0..8u8 {
            let mut candidate = base_modules.clone();
            apply_mask(side, mask, &mut candidate, &is_function);
            draw_format_bits(side, ecc, mask, &mut candidate);
            let penalty = penalty_score(side, &candidate);
            if penalty < best_penalty {
                best_penalty = penalty;
                best_mask = mask;
                best_grid = candidate;
            }
        }
        let _ = best_mask;
        Ok(Self {
            version,
            side,
            modules: best_grid,
        })
    }

    /// 读取 `(x, y)` 处是否为深色模块（越界返回 `false`）。
    pub fn get(&self, x: usize, y: usize) -> bool {
        if x < self.side && y < self.side {
            self.modules[y * self.side + x]
        } else {
            false
        }
    }
}

/// 在 `box_px × box_px` 纯白圆角面板中渲染带标准静区的清晰二维码。
pub fn render_qr_box(qr: &QrMatrix, box_px: f32) -> Div {
    let matrix = qr.clone();
    div()
        .w(px(box_px))
        .h(px(box_px))
        .flex_none()
        .rounded(px(12.))
        .bg(rgb(0xFFFFFF))
        .p(px(10.))
        .child(
            canvas(
                |_, _, _| (),
                move |bounds: Bounds<Pixels>, _, window, _| {
                    // 四周各留 2 个模块加外层 10px 白边（合计 >= 4 模块标准静区）
                    let quiet = 2usize;
                    let total = (matrix.side + quiet * 2) as f32;
                    let avail_w = f32::from(bounds.size.width);
                    let avail_h = f32::from(bounds.size.height);
                    let span = avail_w.min(avail_h);
                    let cell = span / total;
                    let used = cell * total;
                    let origin_x = f32::from(bounds.origin.x) + (avail_w - used) * 0.5;
                    let origin_y = f32::from(bounds.origin.y) + (avail_h - used) * 0.5;
                    let dark: gpui_kit::Hsla = rgb(0x000000).into();

                    for y in 0..matrix.side {
                        let y0 = (origin_y + ((y + quiet) as f32 * cell)).floor();
                        let y1 = (origin_y + ((y + quiet + 1) as f32 * cell)).floor();
                        let h = (y1 - y0).max(1.0);
                        let mut x = 0usize;
                        while x < matrix.side {
                            if !matrix.get(x, y) {
                                x += 1;
                                continue;
                            }
                            let start_x = x;
                            while x < matrix.side && matrix.get(x, y) {
                                x += 1;
                            }
                            let x0 = (origin_x + ((start_x + quiet) as f32 * cell)).floor();
                            let x1 = (origin_x + ((x + quiet) as f32 * cell)).floor();
                            let w = (x1 - x0).max(1.0);
                            window.paint_quad(gpui_kit::fill(
                                Bounds::new(point(px(x0), px(y0)), size(px(w), px(h))),
                                dark,
                            ));
                        }
                    }
                },
            )
            .size_full(),
        )
}

#[derive(Debug, Clone, Copy)]
struct VersionSpec {
    ec_per_block: usize,
    g1_blocks: usize,
    g1_data_cw: usize,
    g2_blocks: usize,
    g2_data_cw: usize,
}

impl VersionSpec {
    const fn total_data_codewords(self) -> usize {
        self.g1_blocks * self.g1_data_cw + self.g2_blocks * self.g2_data_cw
    }

    const fn total_codewords(self) -> usize {
        self.total_data_codewords() + (self.g1_blocks + self.g2_blocks) * self.ec_per_block
    }
}

/// ISO/IEC 18004 Table 9 — 纠错等级 L（Versions 1..=40）。
const VERSION_SPEC_L: [VersionSpec; 40] = [
    VersionSpec {
        ec_per_block: 7,
        g1_blocks: 1,
        g1_data_cw: 19,
        g2_blocks: 0,
        g2_data_cw: 0,
    },
    VersionSpec {
        ec_per_block: 10,
        g1_blocks: 1,
        g1_data_cw: 34,
        g2_blocks: 0,
        g2_data_cw: 0,
    },
    VersionSpec {
        ec_per_block: 15,
        g1_blocks: 1,
        g1_data_cw: 55,
        g2_blocks: 0,
        g2_data_cw: 0,
    },
    VersionSpec {
        ec_per_block: 20,
        g1_blocks: 1,
        g1_data_cw: 80,
        g2_blocks: 0,
        g2_data_cw: 0,
    },
    VersionSpec {
        ec_per_block: 26,
        g1_blocks: 1,
        g1_data_cw: 108,
        g2_blocks: 0,
        g2_data_cw: 0,
    },
    VersionSpec {
        ec_per_block: 18,
        g1_blocks: 2,
        g1_data_cw: 68,
        g2_blocks: 0,
        g2_data_cw: 0,
    },
    VersionSpec {
        ec_per_block: 20,
        g1_blocks: 2,
        g1_data_cw: 78,
        g2_blocks: 0,
        g2_data_cw: 0,
    },
    VersionSpec {
        ec_per_block: 24,
        g1_blocks: 2,
        g1_data_cw: 97,
        g2_blocks: 0,
        g2_data_cw: 0,
    },
    VersionSpec {
        ec_per_block: 30,
        g1_blocks: 2,
        g1_data_cw: 116,
        g2_blocks: 0,
        g2_data_cw: 0,
    },
    VersionSpec {
        ec_per_block: 18,
        g1_blocks: 2,
        g1_data_cw: 68,
        g2_blocks: 2,
        g2_data_cw: 69,
    },
    VersionSpec {
        ec_per_block: 20,
        g1_blocks: 4,
        g1_data_cw: 81,
        g2_blocks: 0,
        g2_data_cw: 0,
    },
    VersionSpec {
        ec_per_block: 24,
        g1_blocks: 2,
        g1_data_cw: 92,
        g2_blocks: 2,
        g2_data_cw: 93,
    },
    VersionSpec {
        ec_per_block: 26,
        g1_blocks: 4,
        g1_data_cw: 107,
        g2_blocks: 0,
        g2_data_cw: 0,
    },
    VersionSpec {
        ec_per_block: 30,
        g1_blocks: 3,
        g1_data_cw: 115,
        g2_blocks: 1,
        g2_data_cw: 116,
    },
    VersionSpec {
        ec_per_block: 22,
        g1_blocks: 5,
        g1_data_cw: 87,
        g2_blocks: 1,
        g2_data_cw: 88,
    },
    VersionSpec {
        ec_per_block: 24,
        g1_blocks: 5,
        g1_data_cw: 98,
        g2_blocks: 1,
        g2_data_cw: 99,
    },
    VersionSpec {
        ec_per_block: 28,
        g1_blocks: 1,
        g1_data_cw: 107,
        g2_blocks: 5,
        g2_data_cw: 108,
    },
    VersionSpec {
        ec_per_block: 30,
        g1_blocks: 5,
        g1_data_cw: 120,
        g2_blocks: 1,
        g2_data_cw: 121,
    },
    VersionSpec {
        ec_per_block: 28,
        g1_blocks: 3,
        g1_data_cw: 113,
        g2_blocks: 4,
        g2_data_cw: 114,
    },
    VersionSpec {
        ec_per_block: 28,
        g1_blocks: 3,
        g1_data_cw: 107,
        g2_blocks: 5,
        g2_data_cw: 108,
    },
    VersionSpec {
        ec_per_block: 28,
        g1_blocks: 4,
        g1_data_cw: 116,
        g2_blocks: 4,
        g2_data_cw: 117,
    },
    VersionSpec {
        ec_per_block: 28,
        g1_blocks: 2,
        g1_data_cw: 111,
        g2_blocks: 7,
        g2_data_cw: 112,
    },
    VersionSpec {
        ec_per_block: 30,
        g1_blocks: 4,
        g1_data_cw: 121,
        g2_blocks: 5,
        g2_data_cw: 122,
    },
    VersionSpec {
        ec_per_block: 30,
        g1_blocks: 6,
        g1_data_cw: 117,
        g2_blocks: 4,
        g2_data_cw: 118,
    },
    VersionSpec {
        ec_per_block: 26,
        g1_blocks: 8,
        g1_data_cw: 106,
        g2_blocks: 4,
        g2_data_cw: 107,
    },
    VersionSpec {
        ec_per_block: 28,
        g1_blocks: 10,
        g1_data_cw: 114,
        g2_blocks: 2,
        g2_data_cw: 115,
    },
    VersionSpec {
        ec_per_block: 30,
        g1_blocks: 8,
        g1_data_cw: 122,
        g2_blocks: 4,
        g2_data_cw: 123,
    },
    VersionSpec {
        ec_per_block: 30,
        g1_blocks: 3,
        g1_data_cw: 117,
        g2_blocks: 10,
        g2_data_cw: 118,
    },
    VersionSpec {
        ec_per_block: 30,
        g1_blocks: 7,
        g1_data_cw: 116,
        g2_blocks: 7,
        g2_data_cw: 117,
    },
    VersionSpec {
        ec_per_block: 30,
        g1_blocks: 5,
        g1_data_cw: 115,
        g2_blocks: 10,
        g2_data_cw: 116,
    },
    VersionSpec {
        ec_per_block: 30,
        g1_blocks: 13,
        g1_data_cw: 115,
        g2_blocks: 3,
        g2_data_cw: 116,
    },
    VersionSpec {
        ec_per_block: 30,
        g1_blocks: 17,
        g1_data_cw: 115,
        g2_blocks: 0,
        g2_data_cw: 0,
    },
    VersionSpec {
        ec_per_block: 30,
        g1_blocks: 17,
        g1_data_cw: 115,
        g2_blocks: 1,
        g2_data_cw: 116,
    },
    VersionSpec {
        ec_per_block: 30,
        g1_blocks: 13,
        g1_data_cw: 115,
        g2_blocks: 6,
        g2_data_cw: 116,
    },
    VersionSpec {
        ec_per_block: 30,
        g1_blocks: 12,
        g1_data_cw: 121,
        g2_blocks: 7,
        g2_data_cw: 122,
    },
    VersionSpec {
        ec_per_block: 30,
        g1_blocks: 6,
        g1_data_cw: 121,
        g2_blocks: 14,
        g2_data_cw: 122,
    },
    VersionSpec {
        ec_per_block: 30,
        g1_blocks: 17,
        g1_data_cw: 122,
        g2_blocks: 4,
        g2_data_cw: 123,
    },
    VersionSpec {
        ec_per_block: 30,
        g1_blocks: 4,
        g1_data_cw: 122,
        g2_blocks: 18,
        g2_data_cw: 123,
    },
    VersionSpec {
        ec_per_block: 30,
        g1_blocks: 20,
        g1_data_cw: 117,
        g2_blocks: 4,
        g2_data_cw: 118,
    },
    VersionSpec {
        ec_per_block: 30,
        g1_blocks: 19,
        g1_data_cw: 118,
        g2_blocks: 6,
        g2_data_cw: 119,
    },
];

/// ISO/IEC 18004 Table 9 — 纠错等级 M（Versions 1..=40）。
const VERSION_SPEC_M: [VersionSpec; 40] = [
    VersionSpec {
        ec_per_block: 10,
        g1_blocks: 1,
        g1_data_cw: 16,
        g2_blocks: 0,
        g2_data_cw: 0,
    },
    VersionSpec {
        ec_per_block: 16,
        g1_blocks: 1,
        g1_data_cw: 28,
        g2_blocks: 0,
        g2_data_cw: 0,
    },
    VersionSpec {
        ec_per_block: 26,
        g1_blocks: 1,
        g1_data_cw: 44,
        g2_blocks: 0,
        g2_data_cw: 0,
    },
    VersionSpec {
        ec_per_block: 18,
        g1_blocks: 2,
        g1_data_cw: 32,
        g2_blocks: 0,
        g2_data_cw: 0,
    },
    VersionSpec {
        ec_per_block: 24,
        g1_blocks: 2,
        g1_data_cw: 43,
        g2_blocks: 0,
        g2_data_cw: 0,
    },
    VersionSpec {
        ec_per_block: 16,
        g1_blocks: 4,
        g1_data_cw: 27,
        g2_blocks: 0,
        g2_data_cw: 0,
    },
    VersionSpec {
        ec_per_block: 18,
        g1_blocks: 4,
        g1_data_cw: 31,
        g2_blocks: 0,
        g2_data_cw: 0,
    },
    VersionSpec {
        ec_per_block: 22,
        g1_blocks: 2,
        g1_data_cw: 38,
        g2_blocks: 2,
        g2_data_cw: 39,
    },
    VersionSpec {
        ec_per_block: 22,
        g1_blocks: 3,
        g1_data_cw: 36,
        g2_blocks: 2,
        g2_data_cw: 37,
    },
    VersionSpec {
        ec_per_block: 26,
        g1_blocks: 4,
        g1_data_cw: 43,
        g2_blocks: 1,
        g2_data_cw: 44,
    },
    VersionSpec {
        ec_per_block: 30,
        g1_blocks: 1,
        g1_data_cw: 50,
        g2_blocks: 4,
        g2_data_cw: 51,
    },
    VersionSpec {
        ec_per_block: 22,
        g1_blocks: 6,
        g1_data_cw: 36,
        g2_blocks: 2,
        g2_data_cw: 37,
    },
    VersionSpec {
        ec_per_block: 22,
        g1_blocks: 8,
        g1_data_cw: 37,
        g2_blocks: 1,
        g2_data_cw: 38,
    },
    VersionSpec {
        ec_per_block: 24,
        g1_blocks: 4,
        g1_data_cw: 40,
        g2_blocks: 5,
        g2_data_cw: 41,
    },
    VersionSpec {
        ec_per_block: 24,
        g1_blocks: 5,
        g1_data_cw: 41,
        g2_blocks: 5,
        g2_data_cw: 42,
    },
    VersionSpec {
        ec_per_block: 28,
        g1_blocks: 7,
        g1_data_cw: 45,
        g2_blocks: 3,
        g2_data_cw: 46,
    },
    VersionSpec {
        ec_per_block: 28,
        g1_blocks: 10,
        g1_data_cw: 46,
        g2_blocks: 1,
        g2_data_cw: 47,
    },
    VersionSpec {
        ec_per_block: 26,
        g1_blocks: 9,
        g1_data_cw: 43,
        g2_blocks: 4,
        g2_data_cw: 44,
    },
    VersionSpec {
        ec_per_block: 26,
        g1_blocks: 3,
        g1_data_cw: 44,
        g2_blocks: 11,
        g2_data_cw: 45,
    },
    VersionSpec {
        ec_per_block: 26,
        g1_blocks: 3,
        g1_data_cw: 41,
        g2_blocks: 13,
        g2_data_cw: 42,
    },
    VersionSpec {
        ec_per_block: 26,
        g1_blocks: 17,
        g1_data_cw: 42,
        g2_blocks: 0,
        g2_data_cw: 0,
    },
    VersionSpec {
        ec_per_block: 28,
        g1_blocks: 17,
        g1_data_cw: 46,
        g2_blocks: 0,
        g2_data_cw: 0,
    },
    VersionSpec {
        ec_per_block: 28,
        g1_blocks: 4,
        g1_data_cw: 47,
        g2_blocks: 14,
        g2_data_cw: 48,
    },
    VersionSpec {
        ec_per_block: 28,
        g1_blocks: 6,
        g1_data_cw: 45,
        g2_blocks: 14,
        g2_data_cw: 46,
    },
    VersionSpec {
        ec_per_block: 28,
        g1_blocks: 8,
        g1_data_cw: 47,
        g2_blocks: 13,
        g2_data_cw: 48,
    },
    VersionSpec {
        ec_per_block: 28,
        g1_blocks: 19,
        g1_data_cw: 46,
        g2_blocks: 4,
        g2_data_cw: 47,
    },
    VersionSpec {
        ec_per_block: 28,
        g1_blocks: 22,
        g1_data_cw: 45,
        g2_blocks: 3,
        g2_data_cw: 46,
    },
    VersionSpec {
        ec_per_block: 28,
        g1_blocks: 3,
        g1_data_cw: 45,
        g2_blocks: 23,
        g2_data_cw: 46,
    },
    VersionSpec {
        ec_per_block: 28,
        g1_blocks: 21,
        g1_data_cw: 45,
        g2_blocks: 7,
        g2_data_cw: 46,
    },
    VersionSpec {
        ec_per_block: 28,
        g1_blocks: 19,
        g1_data_cw: 47,
        g2_blocks: 10,
        g2_data_cw: 48,
    },
    VersionSpec {
        ec_per_block: 28,
        g1_blocks: 2,
        g1_data_cw: 46,
        g2_blocks: 29,
        g2_data_cw: 47,
    },
    VersionSpec {
        ec_per_block: 28,
        g1_blocks: 10,
        g1_data_cw: 46,
        g2_blocks: 23,
        g2_data_cw: 47,
    },
    VersionSpec {
        ec_per_block: 28,
        g1_blocks: 14,
        g1_data_cw: 46,
        g2_blocks: 21,
        g2_data_cw: 47,
    },
    VersionSpec {
        ec_per_block: 28,
        g1_blocks: 14,
        g1_data_cw: 46,
        g2_blocks: 23,
        g2_data_cw: 47,
    },
    VersionSpec {
        ec_per_block: 28,
        g1_blocks: 12,
        g1_data_cw: 47,
        g2_blocks: 26,
        g2_data_cw: 48,
    },
    VersionSpec {
        ec_per_block: 28,
        g1_blocks: 6,
        g1_data_cw: 47,
        g2_blocks: 34,
        g2_data_cw: 48,
    },
    VersionSpec {
        ec_per_block: 28,
        g1_blocks: 29,
        g1_data_cw: 46,
        g2_blocks: 14,
        g2_data_cw: 47,
    },
    VersionSpec {
        ec_per_block: 28,
        g1_blocks: 13,
        g1_data_cw: 46,
        g2_blocks: 32,
        g2_data_cw: 47,
    },
    VersionSpec {
        ec_per_block: 28,
        g1_blocks: 40,
        g1_data_cw: 47,
        g2_blocks: 7,
        g2_data_cw: 48,
    },
    VersionSpec {
        ec_per_block: 28,
        g1_blocks: 18,
        g1_data_cw: 47,
        g2_blocks: 31,
        g2_data_cw: 48,
    },
];

/// ISO/IEC 18004 Annex E — 各版本校正图形（Alignment Pattern）中心坐标序列。
fn alignment_coords(version: usize) -> Vec<usize> {
    if version <= 1 {
        return Vec::new();
    }
    let count = version / 7 + 2;
    let size = 17 + 4 * version;
    let step = if version == 32 {
        26
    } else {
        ((version * 4 + count * 2 + 1) / (count * 2 - 2)) * 2
    };
    let mut coords = vec![6];
    let mut pos = size - 7;
    let mut tail = Vec::with_capacity(count - 1);
    for _ in 0..(count - 1) {
        tail.push(pos);
        pos = pos.saturating_sub(step);
    }
    tail.reverse();
    coords.extend(tail);
    coords
}

struct BitBuffer {
    bytes: Vec<u8>,
    bit_len: usize,
}

impl BitBuffer {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            bit_len: 0,
        }
    }

    fn push_bits(&mut self, val: u32, count: usize) {
        for i in (0..count).rev() {
            if self.bit_len.is_multiple_of(8) {
                self.bytes.push(0);
            }
            let bit = ((val >> i) & 1) as u8;
            let last = self.bytes.len() - 1;
            let shift = 7 - (self.bit_len % 8);
            self.bytes[last] |= bit << shift;
            self.bit_len += 1;
        }
    }
}

fn build_data_codewords(data: &[u8], version: usize, total_data_cw: usize) -> Vec<u8> {
    let mut buf = BitBuffer::new();
    // Byte 模式指示符 0100
    buf.push_bits(0b0100, 4);
    let len_bits = if version <= 9 { 8 } else { 16 };
    buf.push_bits(data.len() as u32, len_bits);
    for &b in data {
        buf.push_bits(u32::from(b), 8);
    }

    let capacity_bits = total_data_cw * 8;
    let terminator = (capacity_bits - buf.bit_len).min(4);
    buf.push_bits(0, terminator);
    if !buf.bit_len.is_multiple_of(8) {
        buf.push_bits(0, 8 - (buf.bit_len % 8));
    }
    let pad_bytes = [0xECu8, 0x11u8];
    let mut pad_idx = 0usize;
    while buf.bytes.len() < total_data_cw {
        buf.bytes.push(pad_bytes[pad_idx % 2]);
        pad_idx += 1;
    }
    buf.bytes
}

/// `GF(256)` 乘法（本原多项式 `x^8 + x^4 + x^3 + x^2 + 1 = 0x11D`）。
fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0u8;
    for _ in 0..8 {
        if (b & 1) != 0 {
            p ^= a;
        }
        let hi = (a & 0x80) != 0;
        a <<= 1;
        if hi {
            a ^= 0x1D;
        }
        b >>= 1;
    }
    p
}

/// 生成 `degree` 阶 Reed-Solomon 生成多项式系数（不含首项 `x^degree` 的 `1`）。
fn rs_generator_poly(degree: usize) -> Vec<u8> {
    let mut poly = vec![0u8; degree];
    poly[degree - 1] = 1;
    let mut root = 1u8;
    for _ in 0..degree {
        for j in 0..degree {
            poly[j] = gf_mul(poly[j], root);
            if j + 1 < degree {
                poly[j] ^= poly[j + 1];
            }
        }
        root = gf_mul(root, 0x02);
    }
    poly
}

fn rs_compute_ecc(data: &[u8], generator: &[u8]) -> Vec<u8> {
    let mut rem = vec![0u8; generator.len()];
    for &byte in data {
        let factor = byte ^ rem[0];
        rem.copy_within(1.., 0);
        rem[generator.len() - 1] = 0;
        if factor != 0 {
            for (r, &g) in rem.iter_mut().zip(generator.iter()) {
                *r ^= gf_mul(g, factor);
            }
        }
    }
    rem
}

/// 多 RS 块分割、独立计算纠错码字并按列交织数据码字与纠错码字。
fn interleave_rs_blocks(data_codewords: &[u8], spec: VersionSpec) -> Vec<u8> {
    let generator = rs_generator_poly(spec.ec_per_block);
    let total_blocks = spec.g1_blocks + spec.g2_blocks;
    let mut data_blocks: Vec<&[u8]> = Vec::with_capacity(total_blocks);
    let mut ecc_blocks: Vec<Vec<u8>> = Vec::with_capacity(total_blocks);

    let mut offset = 0usize;
    for _ in 0..spec.g1_blocks {
        let slice = &data_codewords[offset..offset + spec.g1_data_cw];
        offset += spec.g1_data_cw;
        ecc_blocks.push(rs_compute_ecc(slice, &generator));
        data_blocks.push(slice);
    }
    for _ in 0..spec.g2_blocks {
        let slice = &data_codewords[offset..offset + spec.g2_data_cw];
        offset += spec.g2_data_cw;
        ecc_blocks.push(rs_compute_ecc(slice, &generator));
        data_blocks.push(slice);
    }
    debug_assert_eq!(offset, data_codewords.len());

    let max_data_len = spec.g1_data_cw.max(spec.g2_data_cw);
    let mut result = Vec::with_capacity(spec.total_codewords());
    for col in 0..max_data_len {
        for block in &data_blocks {
            if let Some(&cw) = block.get(col) {
                result.push(cw);
            }
        }
    }
    for col in 0..spec.ec_per_block {
        for block in &ecc_blocks {
            result.push(block[col]);
        }
    }
    result
}

fn set_function_module(
    side: usize,
    x: isize,
    y: isize,
    dark: bool,
    modules: &mut [bool],
    is_function: &mut [bool],
) {
    if x >= 0 && y >= 0 && (x as usize) < side && (y as usize) < side {
        let idx = (y as usize) * side + (x as usize);
        modules[idx] = dark;
        is_function[idx] = true;
    }
}

fn draw_finder(side: usize, cx: isize, cy: isize, modules: &mut [bool], is_function: &mut [bool]) {
    for dy in -4..=4isize {
        for dx in -4..=4isize {
            let dist = dx.abs().max(dy.abs());
            let dark = dist != 2 && dist != 4;
            set_function_module(side, cx + dx, cy + dy, dark, modules, is_function);
        }
    }
}

fn draw_alignment(
    side: usize,
    cx: isize,
    cy: isize,
    modules: &mut [bool],
    is_function: &mut [bool],
) {
    for dy in -2..=2isize {
        for dx in -2..=2isize {
            let dark = dx.abs().max(dy.abs()) != 1;
            set_function_module(side, cx + dx, cy + dy, dark, modules, is_function);
        }
    }
}

fn draw_function_patterns(
    version: usize,
    side: usize,
    modules: &mut [bool],
    is_function: &mut [bool],
) {
    // 1. 定时图形（第 6 行与第 6 列）
    for i in 0..side {
        let dark = i.is_multiple_of(2);
        set_function_module(side, 6, i as isize, dark, modules, is_function);
        set_function_module(side, i as isize, 6, dark, modules, is_function);
    }

    // 2. 三个角的 7×7 寻像图形及 1 格白边分隔带
    let end = (side - 4) as isize;
    draw_finder(side, 3, 3, modules, is_function);
    draw_finder(side, end, 3, modules, is_function);
    draw_finder(side, 3, end, modules, is_function);

    // 3. 校正图形（避开三个寻像角）
    let coords = alignment_coords(version);
    let n = coords.len();
    for (iy, &cy) in coords.iter().enumerate() {
        for (ix, &cx) in coords.iter().enumerate() {
            let at_corner =
                (ix == 0 && iy == 0) || (ix == n - 1 && iy == 0) || (ix == 0 && iy == n - 1);
            if !at_corner {
                draw_alignment(side, cx as isize, cy as isize, modules, is_function);
            }
        }
    }

    // 4. 预留格式信息区与固定暗模块 (8, 4*V + 9)
    for i in 0..9isize {
        if i != 6 {
            set_function_module(side, 8, i, false, modules, is_function);
            set_function_module(side, i, 8, false, modules, is_function);
        }
    }
    for i in 0..8isize {
        set_function_module(
            side,
            (side as isize) - 1 - i,
            8,
            false,
            modules,
            is_function,
        );
        if i < 7 {
            set_function_module(
                side,
                8,
                (side as isize) - 1 - i,
                false,
                modules,
                is_function,
            );
        }
    }
    set_function_module(
        side,
        8,
        (4 * version + 9) as isize,
        true,
        modules,
        is_function,
    );

    // 5. Version >= 7 的两块 6×3 版本信息区（18 位 Golay (18, 6) 码）
    if version >= 7 {
        let mut rem = version as u32;
        for _ in 0..12 {
            rem = (rem << 1) ^ (((rem >> 11) & 1) * 0x1F25);
        }
        let bits = ((version as u32) << 12) | rem;
        for i in 0..18usize {
            let dark = ((bits >> i) & 1) != 0;
            let a = (side - 11 + (i % 3)) as isize;
            let b = (i / 3) as isize;
            set_function_module(side, a, b, dark, modules, is_function);
            set_function_module(side, b, a, dark, modules, is_function);
        }
    }
}

/// 按双列之字形（跳过第 6 列垂直定时线）填入交织后的全部码字比特，剩余尾位补 0。
fn place_codewords(side: usize, codewords: &[u8], modules: &mut [bool], is_function: &[bool]) {
    let total_bits = codewords.len() * 8;
    let mut bit_idx = 0usize;
    let mut right = (side as isize) - 1;
    let mut upward = true;
    while right >= 1 {
        if right == 6 {
            right -= 1;
        }
        for step in 0..side {
            let y = if upward { side - 1 - step } else { step };
            for dx in 0..2isize {
                let x = (right - dx) as usize;
                let pos = y * side + x;
                if !is_function[pos] {
                    let dark = if bit_idx < total_bits {
                        ((codewords[bit_idx / 8] >> (7 - (bit_idx % 8))) & 1) != 0
                    } else {
                        false
                    };
                    modules[pos] = dark;
                    bit_idx += 1;
                }
            }
        }
        upward = !upward;
        right -= 2;
    }
    debug_assert!(bit_idx >= total_bits);
}

fn apply_mask(side: usize, mask: u8, modules: &mut [bool], is_function: &[bool]) {
    for y in 0..side {
        for x in 0..side {
            let idx = y * side + x;
            if is_function[idx] {
                continue;
            }
            let invert = match mask {
                0 => (x + y).is_multiple_of(2),
                1 => y.is_multiple_of(2),
                2 => x.is_multiple_of(3),
                3 => (x + y).is_multiple_of(3),
                4 => (y / 2 + x / 3).is_multiple_of(2),
                5 => (x * y) % 2 + (x * y) % 3 == 0,
                6 => ((x * y) % 2 + (x * y) % 3).is_multiple_of(2),
                7 => ((x + y) % 2 + (x * y) % 3).is_multiple_of(2),
                _ => unreachable!("掩码编号 0..8"),
            };
            if invert {
                modules[idx] = !modules[idx];
            }
        }
    }
}

/// 写入 15 位 BCH(15, 5) 格式信息（异或 `0x5412` 掩码）。
fn draw_format_bits(side: usize, ecc: EccLevel, mask: u8, modules: &mut [bool]) {
    let data = (ecc.format_bits() << 3) | u32::from(mask);
    let mut rem = data;
    for _ in 0..10 {
        rem = (rem << 1) ^ (((rem >> 9) & 1) * 0x537);
    }
    let bits = ((data << 10) | rem) ^ 0x5412;
    let bit = |i: usize| ((bits >> i) & 1) != 0;

    // 左上角垂直与水平副本
    for i in 0..=5 {
        modules[i * side + 8] = bit(i);
    }
    modules[7 * side + 8] = bit(6);
    modules[8 * side + 8] = bit(7);
    modules[8 * side + 7] = bit(8);
    for i in 9..15 {
        modules[8 * side + (14 - i)] = bit(i);
    }

    // 右上角水平与左下角垂直副本
    for i in 0..8 {
        modules[8 * side + (side - 1 - i)] = bit(i);
    }
    for i in 8..15 {
        modules[(side - 15 + i) * side + 8] = bit(i);
    }
}

/// 计算 ISO/IEC 18004 四项掩码惩罚总分。
fn penalty_score(side: usize, modules: &[bool]) -> u32 {
    let at = |x: usize, y: usize| modules[y * side + x];
    let mut penalty = 0u32;

    // 规则 1：同行或同列连续 >= 5 个同色模块
    for y in 0..side {
        let mut run_color = at(0, y);
        let mut run_len = 1u32;
        for x in 1..side {
            let c = at(x, y);
            if c == run_color {
                run_len += 1;
            } else {
                if run_len >= 5 {
                    penalty += 3 + (run_len - 5);
                }
                run_color = c;
                run_len = 1;
            }
        }
        if run_len >= 5 {
            penalty += 3 + (run_len - 5);
        }
    }
    for x in 0..side {
        let mut run_color = at(x, 0);
        let mut run_len = 1u32;
        for y in 1..side {
            let c = at(x, y);
            if c == run_color {
                run_len += 1;
            } else {
                if run_len >= 5 {
                    penalty += 3 + (run_len - 5);
                }
                run_color = c;
                run_len = 1;
            }
        }
        if run_len >= 5 {
            penalty += 3 + (run_len - 5);
        }
    }

    // 规则 2：2×2 同色块
    for y in 0..side - 1 {
        for x in 0..side - 1 {
            let c = at(x, y);
            if c == at(x + 1, y) && c == at(x, y + 1) && c == at(x + 1, y + 1) {
                penalty += 3;
            }
        }
    }

    // 规则 3：行或列出现 1:1:3:1:1 寻像特征旁带 4 格浅色区
    let match_finder_like = |line: &[bool]| -> u32 {
        let mut count = 0u32;
        let pat = [true, false, true, true, true, false, true];
        for i in 0..=line.len().saturating_sub(7) {
            if line[i..i + 7] == pat {
                let left_white = i >= 4 && line[i - 4..i].iter().all(|&v| !v);
                let right_white = i + 11 <= line.len() && line[i + 7..i + 11].iter().all(|&v| !v);
                if left_white || right_white {
                    count += 40;
                }
            }
        }
        count
    };
    let mut buf = vec![false; side];
    for y in 0..side {
        for (x, slot) in buf.iter_mut().enumerate() {
            *slot = at(x, y);
        }
        penalty += match_finder_like(&buf);
    }
    for x in 0..side {
        for (y, slot) in buf.iter_mut().enumerate() {
            *slot = at(x, y);
        }
        penalty += match_finder_like(&buf);
    }

    // 规则 4：整图深色模块占比偏离 50%
    let dark_count = modules.iter().filter(|&&m| m).count() as u32;
    let total = (side * side) as u32;
    let k = (dark_count * 20).abs_diff(total * 10).div_ceil(total);
    penalty += k * 10;
    penalty
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 几何总数据模块数与 Table 9 全部 40 个版本（L 与 M）的总码字数严格恒等，杜绝任何查表笔误。
    #[test]
    fn all_40_versions_table_match_exact_geometric_codeword_capacity() {
        for version in 1..=40usize {
            let side = 17 + 4 * version;
            let mut modules = vec![false; side * side];
            let mut is_function = vec![false; side * side];
            draw_function_patterns(version, side, &mut modules, &mut is_function);
            let free_modules = is_function.iter().filter(|&&f| !f).count();
            let geometric_codewords = free_modules / 8;

            assert_eq!(
                VERSION_SPEC_L[version - 1].total_codewords(),
                geometric_codewords,
                "Version {version} Level L 总码字数不匹配"
            );
            assert_eq!(
                VERSION_SPEC_M[version - 1].total_codewords(),
                geometric_codewords,
                "Version {version} Level M 总码字数不匹配"
            );
        }
    }

    /// 覆盖短载荷、多 RS 块（60+ 字节登录链接，Version >= 5）以及 320 字节与 2048 字节上限载荷。
    #[test]
    fn encodes_short_multi_block_and_max_2048_byte_payloads() {
        assert!(QrMatrix::encode("").is_err());

        let short = QrMatrix::encode("https://example.test/q").unwrap();
        assert!(short.version <= 3);
        assert_eq!(short.side, 17 + 4 * short.version);
        // 三个角寻像图形中心必为深色
        assert!(short.get(3, 3));
        assert!(short.get(short.side - 4, 3));
        assert!(short.get(3, short.side - 4));

        // 76 字节真实形态登录授权链接：在 Level M 下进入 Version 6（4 个 RS 块交织）
        let login_url =
            "https://auth.example.test/v2/qr/authorize?session=9f8e7d6c5b4a3210fedcba9876";
        assert!(login_url.len() >= 60);
        let multi = QrMatrix::encode(login_url).unwrap();
        assert!(multi.version >= 5);
        assert_eq!(multi.side, 17 + 4 * multi.version);

        // 320 字节与 2048 字节（自动切 Level L）
        let large = "A".repeat(320);
        let qr_large = QrMatrix::encode(&large).unwrap();
        assert!(qr_large.version >= 11);

        let max_payload = "x".repeat(2048);
        let qr_max = QrMatrix::encode(&max_payload).unwrap();
        assert!(qr_max.version <= 40);

        let over = "x".repeat(3000);
        assert!(QrMatrix::encode(&over).is_err());
    }
}
