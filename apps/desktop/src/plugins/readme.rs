//! 插件说明（README）的安全块级渲染：照设计文档 5.14，只渲染标题、段落、列表与代码，不加载图片、不解析 HTML。

use gpui_kit::{Div, FontWeight, ParentElement as _, Styled as _, div, px};

use crate::theme;
use crate::widgets;

/// 解析后的块级节点。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    Heading { level: u8, text: String },
    Paragraph(String),
    List(Vec<String>),
    Code(String),
}

/// 把 Markdown 文本解析为受限的安全块列表：
/// - 支持 ATX 标题（`#`..`######`）、段落、无序/有序列表、围栏代码块（```` ``` ```` / `~~~`）
/// - 屏蔽图片语法（`![alt](url)` 不保留 URL、不加载图片）
/// - 链接 `[文字](url)` 仅保留文字，不生成外部可点图片或原始 HTML
/// - 剥离原始 HTML 标签（`<...>`）
pub fn parse(input: &str) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut paragraph: Vec<String> = Vec::new();
    let mut list: Vec<String> = Vec::new();
    let mut fence: Option<char> = None;
    let mut code_lines: Vec<String> = Vec::new();

    let flush_paragraph = |paragraph: &mut Vec<String>, blocks: &mut Vec<Block>| {
        if !paragraph.is_empty() {
            let joined = clean_inline(&paragraph.join(" "));
            if !joined.is_empty() {
                blocks.push(Block::Paragraph(joined));
            }
            paragraph.clear();
        }
    };
    let flush_list = |list: &mut Vec<String>, blocks: &mut Vec<Block>| {
        if !list.is_empty() {
            blocks.push(Block::List(std::mem::take(list)));
        }
    };

    for raw in input.lines() {
        let line = raw.trim_end_matches('\r');
        let trimmed = line.trim();

        if let Some(mark) = fence {
            if is_fence_close(trimmed, mark) {
                blocks.push(Block::Code(code_lines.join("\n")));
                code_lines.clear();
                fence = None;
            } else {
                code_lines.push(line.to_owned());
            }
            continue;
        }

        if let Some(mark) = fence_open(trimmed) {
            flush_paragraph(&mut paragraph, &mut blocks);
            flush_list(&mut list, &mut blocks);
            fence = Some(mark);
            continue;
        }

        if trimmed.is_empty() {
            flush_paragraph(&mut paragraph, &mut blocks);
            flush_list(&mut list, &mut blocks);
            continue;
        }

        // 跳过纯分隔线（--- / *** / ___）
        if is_thematic_break(trimmed) {
            flush_paragraph(&mut paragraph, &mut blocks);
            flush_list(&mut list, &mut blocks);
            continue;
        }

        if let Some((level, text)) = parse_heading(trimmed) {
            flush_paragraph(&mut paragraph, &mut blocks);
            flush_list(&mut list, &mut blocks);
            let cleaned = clean_inline(text);
            if !cleaned.is_empty() {
                blocks.push(Block::Heading {
                    level,
                    text: cleaned,
                });
            }
            continue;
        }

        if let Some(item) = parse_list_item(trimmed) {
            flush_paragraph(&mut paragraph, &mut blocks);
            let cleaned = clean_inline(item);
            if !cleaned.is_empty() {
                list.push(cleaned);
            }
            continue;
        }

        flush_list(&mut list, &mut blocks);
        // 引用块前缀 `>` 剥离后按段落展示
        let body = trimmed.strip_prefix('>').map_or(trimmed, str::trim_start);
        paragraph.push(body.to_owned());
    }

    if fence.is_some() {
        blocks.push(Block::Code(code_lines.join("\n")));
    }
    flush_paragraph(&mut paragraph, &mut blocks);
    flush_list(&mut list, &mut blocks);
    blocks
}

/// 将安全解析后的 README 渲染为 GPUI 元素。
pub fn render(input: &str) -> Div {
    let blocks = parse(input);
    if blocks.is_empty() {
        return widgets::note(
            tr!("暂无说明内容", "暫無說明內容", "No documentation available"),
            false,
        );
    }
    div()
        .flex()
        .flex_col()
        .gap(px(10.))
        .children(blocks.into_iter().map(render_block))
}

fn render_block(block: Block) -> Div {
    match block {
        Block::Heading { level, text } => {
            let (size, top) = match level {
                1 => (16., 6.),
                2 => (14.5, 4.),
                _ => (13.5, 2.),
            };
            div()
                .mt(px(top))
                .text_size(px(size))
                .line_height(px(size + 7.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme::ink())
                .child(text)
        }
        Block::Paragraph(text) => div()
            .text_size(px(13.))
            .line_height(px(21.))
            .text_color(theme::ink_2())
            .child(text),
        Block::List(items) => {
            div()
                .flex()
                .flex_col()
                .gap(px(5.))
                .pl(px(4.))
                .children(items.into_iter().map(|item| {
                    div()
                        .flex()
                        .items_start()
                        .gap(px(8.))
                        .text_size(px(13.))
                        .line_height(px(20.))
                        .text_color(theme::ink_2())
                        .child(div().flex_none().text_color(theme::ink_3()).child("•"))
                        .child(div().flex_1().min_w_0().child(item))
                }))
        }
        Block::Code(code) => widgets::mono(div())
            .w_full()
            .px(px(12.))
            .py(px(10.))
            .rounded(px(widgets::CONTROL_RADIUS))
            .bg(theme::sunken())
            .border_1()
            .border_color(theme::rule())
            .text_size(px(12.))
            .line_height(px(18.))
            .text_color(theme::ink())
            .child(code),
    }
}

fn fence_open(trimmed: &str) -> Option<char> {
    if trimmed.starts_with("```") {
        Some('`')
    } else if trimmed.starts_with("~~~") {
        Some('~')
    } else {
        None
    }
}

fn is_fence_close(trimmed: &str, mark: char) -> bool {
    let count = trimmed.chars().take_while(|&c| c == mark).count();
    count >= 3 && trimmed[count..].trim().is_empty()
}

fn is_thematic_break(trimmed: &str) -> bool {
    let mut chars = trimmed.chars().filter(|c| !c.is_whitespace());
    let Some(first) = chars.next() else {
        return false;
    };
    if !matches!(first, '-' | '*' | '_') {
        return false;
    }
    let mut count = 1usize;
    for ch in chars {
        if ch != first {
            return false;
        }
        count += 1;
    }
    count >= 3
}

fn parse_heading(trimmed: &str) -> Option<(u8, &str)> {
    let level = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&level) {
        return None;
    }
    let rest = trimmed[level..].strip_prefix(' ')?;
    let text = rest.trim().trim_end_matches('#').trim();
    Some((level as u8, text))
}

fn parse_list_item(trimmed: &str) -> Option<&str> {
    if let Some(rest) = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| trimmed.strip_prefix("+ "))
    {
        return Some(rest.trim());
    }
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0 {
        let rest = &trimmed[digits..];
        if let Some(body) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")) {
            return Some(body.trim());
        }
    }
    None
}

/// 清洗行内 Markdown：移除图片、剥离 HTML 标签、把链接收敛为纯文本、去掉强调符号（行内代码原样保留内容）。
fn clean_inline(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;

    while i < len {
        // 行内代码：`code` 原样保留其中的字符（含 `<` 等），不当作 HTML 剥离
        if chars[i] == '`' {
            let start = i + 1;
            let mut end = start;
            while end < len && chars[end] != '`' {
                end += 1;
            }
            if end < len {
                out.push('`');
                for &c in &chars[start..end] {
                    out.push(c);
                }
                out.push('`');
                i = end + 1;
                continue;
            }
        }

        // 图片 ![alt](url)：完全忽略，不加载也不保留外链
        if chars[i] == '!'
            && i + 1 < len
            && chars[i + 1] == '['
            && let Some(after) = skip_bracket_link(&chars, i + 1)
        {
            i = after;
            continue;
        }

        // 链接 [label](url)：仅保留 label 文字
        if chars[i] == '['
            && let Some((label, after)) = extract_bracket_link(&chars, i)
        {
            out.push_str(&clean_inline(&label));
            i = after;
            continue;
        }

        // 原始 HTML 标签：<tag ...> 或 </tag> 或 <!-- ... --> 剥离
        if chars[i] == '<'
            && let Some(after) = skip_html_tag(&chars, i)
        {
            i = after;
            continue;
        }

        // 常见强调符号 ** / __ / ~~ 去掉外框保留正文
        if matches!(chars[i], '*' | '_' | '~') && i + 1 < len && chars[i + 1] == chars[i] {
            i += 2;
            continue;
        }

        out.push(chars[i]);
        i += 1;
    }

    // 折叠多余空白
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn skip_bracket_link(chars: &[char], open: usize) -> Option<usize> {
    extract_bracket_link(chars, open).map(|(_, after)| after)
}

fn extract_bracket_link(chars: &[char], open: usize) -> Option<(String, usize)> {
    let len = chars.len();
    let mut close_bracket = open + 1;
    while close_bracket < len && chars[close_bracket] != ']' {
        close_bracket += 1;
    }
    if close_bracket + 1 >= len || chars[close_bracket + 1] != '(' {
        return None;
    }
    let mut close_paren = close_bracket + 2;
    let mut depth = 1usize;
    while close_paren < len && depth > 0 {
        match chars[close_paren] {
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => {}
        }
        close_paren += 1;
    }
    if depth != 0 {
        return None;
    }
    let label: String = chars[open + 1..close_bracket].iter().collect();
    Some((label, close_paren))
}

fn skip_html_tag(chars: &[char], open: usize) -> Option<usize> {
    let len = chars.len();
    if open + 1 >= len {
        return None;
    }
    let next = chars[open + 1];
    if !(next.is_ascii_alphabetic() || matches!(next, '/' | '!')) {
        return None;
    }
    let mut i = open + 2;
    while i < len && chars[i] != '>' {
        i += 1;
    }
    (i < len).then_some(i + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_headings_paragraphs_lists_and_fenced_code() {
        let md = "\
# 插件说明

第一段文字，带 **加粗** 与 [链接](https://example.com) 和 `inline_code`。

## 使用方法

- 第一条
- 第二条

1. 步骤一
2. 步骤二

```python
print('<kept>')
```
";
        let blocks = parse(md);
        assert_eq!(
            blocks,
            vec![
                Block::Heading {
                    level: 1,
                    text: "插件说明".to_owned(),
                },
                Block::Paragraph("第一段文字，带 加粗 与 链接 和 `inline_code`。".to_owned()),
                Block::Heading {
                    level: 2,
                    text: "使用方法".to_owned(),
                },
                Block::List(vec!["第一条".to_owned(), "第二条".to_owned(),]),
                Block::List(vec!["步骤一".to_owned(), "步骤二".to_owned(),]),
                Block::Code("print('<kept>')".to_owned()),
            ]
        );
    }

    #[test]
    fn strips_images_and_raw_html_without_breaking_text() {
        let md = "\
![badge](https://img.shields.io/badge/a-b.svg)

<div>安全正文 <img src=\"https://evil.test/x.png\"/> <span>保留</span></div>

比较 3 < 5 且 `<tag>` 保留。
";
        let blocks = parse(md);
        assert_eq!(
            blocks,
            vec![
                Block::Paragraph("安全正文 保留".to_owned()),
                Block::Paragraph("比较 3 < 5 且 `<tag>` 保留。".to_owned()),
            ]
        );
    }
}
