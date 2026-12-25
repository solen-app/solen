//! 纯 Rust 软字幕解析与编码转换：
//! - 解析本地 `.srt`、`.vtt`（WebVTT）、`.ass` / `.ssa` 软字幕文件；
//! - 封装为 Matroska `subrip`（`S_TEXT/UTF8`）、Matroska `ass`（`S_TEXT/ASS`）与 MP4/MOV `mov_text`（TX3G）；
//! - 支持容器互转时在 `subrip` / `ass` / `mov_text` 包载荷间双向无损转换文本与时间轴。

use std::collections::BTreeMap;
use std::io::Read as _;
use std::path::Path;

use crate::error::ToolboxError;
use crate::safety::validate_regular_input;

/// 单个外挂文本字幕文件最大允许大小（32 MiB），防止恶意或伪装大文件导致内存耗尽。
const MAX_SUBTITLE_BYTES: u64 = 32 * 1024 * 1024;

/// 一条已解析的字幕时间轴条目（时间单位均为微秒）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleCue {
    pub start_us: i64,
    pub end_us: i64,
    pub text: String,
    /// 原生 ASS 对话字段（仅当来源为 `.ass`/`.ssa` 时保留 `Layer,Style,Name,MarginL,MarginR,MarginV,Effect,Text`）。
    pub ass_dialogue: Option<AssDialogue>,
}

/// ASS 单条对话事件字段（供 Matroska `S_TEXT/ASS` 保留完整样式）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssDialogue {
    pub read_order: u32,
    pub layer: i32,
    pub style: String,
    pub name: String,
    pub margin_l: String,
    pub margin_r: String,
    pub margin_v: String,
    pub effect: String,
    pub raw_text: String,
}

/// 识别出的外挂字幕源格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubtitleFormat {
    Srt,
    Vtt,
    Ass,
}

/// 解析完成的外挂字幕文档。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSubtitle {
    pub format: SubtitleFormat,
    /// ASS 文件的 `[Script Info]` 与 `[V4+ Styles]` 头部（写入 Matroska `codecpar->extradata`）。
    pub ass_header: Option<Vec<u8>>,
    pub cues: Vec<SubtitleCue>,
}

/// 准备写入目标容器的单条字幕包。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedSubtitlePacket {
    pub start_us: i64,
    pub duration_us: i64,
    pub data: Vec<u8>,
}

/// 读取并解析本地 `.srt` / `.vtt` / `.ass` / `.ssa` 文件（严格校验常规文件并限制大小）。
pub fn parse_subtitle_file(path: &Path) -> Result<ParsedSubtitle, ToolboxError> {
    let size = validate_regular_input(path)?;
    if size > MAX_SUBTITLE_BYTES {
        return Err(ToolboxError::SubtitleParse {
            path: path.to_path_buf(),
            reason: format!(
                "字幕文件过大（{} 字节，上限 {} MiB）",
                size,
                MAX_SUBTITLE_BYTES / (1024 * 1024)
            ),
        });
    }
    let file = std::fs::File::open(path).map_err(|e| ToolboxError::io("读取字幕文件", path, e))?;
    let mut raw = Vec::new();
    file.take(MAX_SUBTITLE_BYTES + 1)
        .read_to_end(&mut raw)
        .map_err(|e| ToolboxError::io("读取字幕文件", path, e))?;
    if raw.len() as u64 > MAX_SUBTITLE_BYTES {
        return Err(ToolboxError::SubtitleParse {
            path: path.to_path_buf(),
            reason: "字幕文件超过 32 MiB 大小限制".to_owned(),
        });
    }
    let text = decode_utf8_strip_bom(&raw, path)?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    let format = match ext.as_deref() {
        Some("srt") => SubtitleFormat::Srt,
        Some("vtt") => SubtitleFormat::Vtt,
        Some("ass" | "ssa") => SubtitleFormat::Ass,
        _ => {
            let trimmed = text.trim_start();
            if trimmed.starts_with("WEBVTT") {
                SubtitleFormat::Vtt
            } else if trimmed.contains("[Script Info]") || trimmed.contains("[Events]") {
                SubtitleFormat::Ass
            } else {
                SubtitleFormat::Srt
            }
        }
    };
    let parsed = match format {
        SubtitleFormat::Srt => parse_srt(&text),
        SubtitleFormat::Vtt => parse_vtt(&text),
        SubtitleFormat::Ass => parse_ass(&text),
    }
    .map_err(|reason| ToolboxError::SubtitleParse {
        path: path.to_path_buf(),
        reason,
    })?;
    if parsed.cues.is_empty() {
        return Err(ToolboxError::SubtitleParse {
            path: path.to_path_buf(),
            reason: "字幕文件中没有有效的时间轴条目".to_owned(),
        });
    }
    Ok(parsed)
}

fn decode_utf8_strip_bom(raw: &[u8], path: &Path) -> Result<String, ToolboxError> {
    let bytes = raw.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(raw);
    let text = std::str::from_utf8(bytes).map_err(|_| ToolboxError::SubtitleParse {
        path: path.to_path_buf(),
        reason: "字幕文件不是有效的 UTF-8 编码".to_owned(),
    })?;
    Ok(text.replace("\r\n", "\n").replace('\r', "\n"))
}

/// 解析 SRT 文本。
pub fn parse_srt(input: &str) -> Result<ParsedSubtitle, String> {
    let mut cues = Vec::new();
    for block in input.split("\n\n") {
        let lines: Vec<&str> = block
            .lines()
            .map(str::trim_end)
            .filter(|l| !l.trim().is_empty())
            .collect();
        if lines.is_empty() {
            continue;
        }
        let time_idx = lines.iter().position(|line| line.contains("-->"));
        let Some(idx) = time_idx else { continue };
        let Some((start_us, end_us)) = parse_arrow_times(lines[idx]) else {
            continue;
        };
        if end_us <= start_us {
            continue;
        }
        let body = lines[idx + 1..].join("\n");
        let text = body.trim().to_owned();
        if text.is_empty() {
            continue;
        }
        cues.push(SubtitleCue {
            start_us,
            end_us,
            text,
            ass_dialogue: None,
        });
    }
    cues.sort_by_key(|c| (c.start_us, c.end_us));
    Ok(ParsedSubtitle {
        format: SubtitleFormat::Srt,
        ass_header: None,
        cues,
    })
}

/// 解析 WebVTT 文本。
pub fn parse_vtt(input: &str) -> Result<ParsedSubtitle, String> {
    let mut cues = Vec::new();
    for block in input.split("\n\n") {
        let lines: Vec<&str> = block.lines().map(str::trim_end).collect();
        if lines.is_empty() {
            continue;
        }
        let first = lines[0].trim();
        if first.starts_with("WEBVTT")
            || first.starts_with("NOTE")
            || first.starts_with("STYLE")
            || first.starts_with("REGION")
        {
            continue;
        }
        let Some(idx) = lines.iter().position(|line| line.contains("-->")) else {
            continue;
        };
        let Some((start_us, end_us)) = parse_arrow_times(lines[idx]) else {
            continue;
        };
        if end_us <= start_us {
            continue;
        }
        let body = lines[idx + 1..].join("\n");
        let cleaned = strip_vtt_tags(&body).trim().to_owned();
        if cleaned.is_empty() {
            continue;
        }
        cues.push(SubtitleCue {
            start_us,
            end_us,
            text: cleaned,
            ass_dialogue: None,
        });
    }
    cues.sort_by_key(|c| (c.start_us, c.end_us));
    Ok(ParsedSubtitle {
        format: SubtitleFormat::Vtt,
        ass_header: None,
        cues,
    })
}

/// 解析 ASS / SSA 文本并保留完整脚本头供 Matroska 原生封装。
pub fn parse_ass(input: &str) -> Result<ParsedSubtitle, String> {
    let mut header_lines = Vec::new();
    let mut in_events = false;
    let mut past_events = false;
    let mut cues = Vec::new();
    let mut read_order: u32 = 0;

    for line in input.lines() {
        let trimmed = line.trim();
        if trimmed.eq_ignore_ascii_case("[Events]") {
            in_events = true;
            past_events = false;
            header_lines.push(line.to_owned());
            continue;
        }
        if !in_events {
            if !past_events {
                header_lines.push(line.to_owned());
            }
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_events = false;
            past_events = true;
            continue;
        }
        if trimmed.starts_with("Format:") {
            header_lines.push(line.to_owned());
            continue;
        }
        let Some(rest) = trimmed.strip_prefix("Dialogue:") else {
            continue;
        };
        let fields: Vec<&str> = rest.trim_start().splitn(10, ',').collect();
        if fields.len() < 10 {
            continue;
        }
        let layer = fields[0].trim().parse::<i32>().unwrap_or(0);
        let Some(start_us) = parse_ass_timestamp(fields[1].trim()) else {
            continue;
        };
        let Some(end_us) = parse_ass_timestamp(fields[2].trim()) else {
            continue;
        };
        if end_us <= start_us {
            continue;
        }
        let raw_text = fields[9].to_owned();
        let plain = strip_ass_overrides(&raw_text);
        if plain.is_empty() {
            continue;
        }
        cues.push(SubtitleCue {
            start_us,
            end_us,
            text: plain,
            ass_dialogue: Some(AssDialogue {
                read_order,
                layer,
                style: fields[3].trim().to_owned(),
                name: fields[4].trim().to_owned(),
                margin_l: fields[5].trim().to_owned(),
                margin_r: fields[6].trim().to_owned(),
                margin_v: fields[7].trim().to_owned(),
                effect: fields[8].trim().to_owned(),
                raw_text,
            }),
        });
        read_order = read_order.saturating_add(1);
    }

    cues.sort_by_key(|c| (c.start_us, c.end_us));
    let mut header = header_lines.join("\n");
    if !header.ends_with('\n') {
        header.push('\n');
    }
    Ok(ParsedSubtitle {
        format: SubtitleFormat::Ass,
        ass_header: Some(header.into_bytes()),
        cues,
    })
}

/// 将 `00:01:02,345 --> 00:01:05,678` 或 WebVTT `01:02.345 --> 01:05.678 align:center` 解析为微秒。
fn parse_arrow_times(line: &str) -> Option<(i64, i64)> {
    let (left, right) = line.split_once("-->")?;
    let start_str = left.trim();
    let end_str = right.split_whitespace().next()?.trim();
    Some((
        parse_hms_timestamp(start_str)?,
        parse_hms_timestamp(end_str)?,
    ))
}

fn parse_hms_timestamp(s: &str) -> Option<i64> {
    let normalized = s.replace(',', ".");
    let (hms, frac) = match normalized.split_once('.') {
        Some((h, f)) => (h, f),
        None => (normalized.as_str(), "0"),
    };
    let parts: Vec<&str> = hms.split(':').collect();
    let (hours, minutes, seconds) = match parts.as_slice() {
        [m, s] => (0i64, m.parse::<i64>().ok()?, s.parse::<i64>().ok()?),
        [h, m, s] => (
            h.parse::<i64>().ok()?,
            m.parse::<i64>().ok()?,
            s.parse::<i64>().ok()?,
        ),
        _ => return None,
    };
    let mut digits = frac
        .chars()
        .take(6)
        .filter(char::is_ascii_digit)
        .collect::<String>();
    while digits.len() < 6 {
        digits.push('0');
    }
    let micros = digits.parse::<i64>().ok()?;
    let total_secs = hours
        .checked_mul(3600)?
        .checked_add(minutes.checked_mul(60)?)?
        .checked_add(seconds)?;
    total_secs.checked_mul(1_000_000)?.checked_add(micros)
}

/// 解析 ASS 时间戳 `H:MM:SS.cc`（百分之一秒）。
fn parse_ass_timestamp(s: &str) -> Option<i64> {
    let (hms, centis) = match s.split_once('.') {
        Some((h, c)) => (h, c),
        None => (s, "0"),
    };
    let parts: Vec<&str> = hms.split(':').collect();
    if parts.len() != 3 {
        return None;
    }
    let h = parts[0].parse::<i64>().ok()?;
    let m = parts[1].parse::<i64>().ok()?;
    let sec = parts[2].parse::<i64>().ok()?;
    let cs = centis
        .chars()
        .take(2)
        .filter(char::is_ascii_digit)
        .collect::<String>();
    let cs_val = if cs.is_empty() {
        0
    } else if cs.len() == 1 {
        cs.parse::<i64>().ok()? * 10
    } else {
        cs.parse::<i64>().ok()?
    };
    let total_secs = h
        .checked_mul(3600)?
        .checked_add(m.checked_mul(60)?)?
        .checked_add(sec)?;
    total_secs
        .checked_mul(1_000_000)?
        .checked_add(cs_val * 10_000)
}

/// 去除 WebVTT 行内标签（如 `<c.yellow>`、`<i>`）。
fn strip_vtt_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_tag = false;
    for ch in text.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

/// 去除 ASS `{...}` 样式覆写块并将 `\N`/`\n`/`\h` 规范为换行或空格。
pub fn strip_ass_overrides(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut depth = 0usize;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '{' {
            depth += 1;
            continue;
        }
        if ch == '}' && depth > 0 {
            depth -= 1;
            continue;
        }
        if depth > 0 {
            continue;
        }
        if ch == '\\'
            && let Some(&next) = chars.peek()
        {
            match next {
                'N' | 'n' => {
                    chars.next();
                    out.push('\n');
                    continue;
                }
                'h' => {
                    chars.next();
                    out.push(' ');
                    continue;
                }
                _ => {}
            }
        }
        out.push(ch);
    }
    out.trim().to_owned()
}

/// 解码 MP4/MOV `mov_text`（TX3G）包载荷中的 UTF-8 字幕文本（前 2 字节大端长度）。
pub fn decode_mov_text_packet(data: &[u8]) -> Option<String> {
    if data.len() < 2 {
        return None;
    }
    let len = u16::from_be_bytes([data[0], data[1]]) as usize;
    if len == 0 || data.len() < 2 + len {
        return None;
    }
    let text = std::str::from_utf8(&data[2..2 + len]).ok()?.trim();
    if text.is_empty() {
        None
    } else {
        Some(text.to_owned())
    }
}

/// 编码单条文本为 MP4/MOV `mov_text`（TX3G）包载荷（2 字节大端长度 + UTF-8 正文）。
pub fn encode_mov_text_packet(text: &str) -> Result<Vec<u8>, ToolboxError> {
    let bytes = text.as_bytes();
    let len = u16::try_from(bytes.len()).map_err(|_| {
        ToolboxError::InvalidInput(format!(
            "单条字幕超过 mov_text 65535 字节限制：{} 字节",
            bytes.len()
        ))
    })?;
    let mut out = Vec::with_capacity(2 + bytes.len());
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(bytes);
    Ok(out)
}

/// 从 Matroska `S_TEXT/ASS` 数据包（`ReadOrder,Layer,Style,Name,MarginL,MarginR,MarginV,Effect,Text`）提取纯文本。
pub fn decode_mkv_ass_packet(data: &[u8]) -> Option<String> {
    let s = std::str::from_utf8(data).ok()?;
    let mut parts = s.splitn(9, ',');
    for _ in 0..8 {
        parts.next()?;
    }
    let text = strip_ass_overrides(parts.next()?);
    if text.is_empty() { None } else { Some(text) }
}

/// 将已解析字幕按目标容器编码为待写数据包序列（支持按 `clip_start_us` / `clip_end_us` 裁切平移）。
pub fn encode_cues_for_subrip(
    cues: &[SubtitleCue],
    clip_start_us: i64,
    clip_end_us: Option<i64>,
) -> Vec<EncodedSubtitlePacket> {
    let mut out = Vec::new();
    let mut last_start = 0i64;
    for cue in cues {
        let Some((s, e)) = clip_cue_window(cue.start_us, cue.end_us, clip_start_us, clip_end_us)
        else {
            continue;
        };
        let start_us = s.max(last_start);
        if e <= start_us || cue.text.trim().is_empty() {
            continue;
        }
        last_start = start_us;
        out.push(EncodedSubtitlePacket {
            start_us,
            duration_us: e - start_us,
            data: cue.text.as_bytes().to_vec(),
        });
    }
    out
}

/// 将 ASS 字幕编码为 Matroska `S_TEXT/ASS` 包序列（保留全部样式与特效）。
pub fn encode_cues_for_mkv_ass(
    cues: &[SubtitleCue],
    clip_start_us: i64,
    clip_end_us: Option<i64>,
) -> Vec<EncodedSubtitlePacket> {
    let mut out = Vec::new();
    let mut last_start = 0i64;
    for (idx, cue) in cues.iter().enumerate() {
        let Some((s, e)) = clip_cue_window(cue.start_us, cue.end_us, clip_start_us, clip_end_us)
        else {
            continue;
        };
        let start_us = s.max(last_start);
        if e <= start_us {
            continue;
        }
        last_start = start_us;
        let payload = if let Some(d) = &cue.ass_dialogue {
            format!(
                "{},{},{},{},{},{},{},{},{}",
                d.read_order,
                d.layer,
                d.style,
                d.name,
                d.margin_l,
                d.margin_r,
                d.margin_v,
                d.effect,
                d.raw_text
            )
        } else {
            format!("{idx},0,Default,,0,0,0,,{}", cue.text.replace('\n', "\\N"))
        };
        out.push(EncodedSubtitlePacket {
            start_us,
            duration_us: e - start_us,
            data: payload.into_bytes(),
        });
    }
    out
}

/// 将字幕经扫描线算法（O(N log N)）切分为严格不重叠的 `mov_text`（MP4/MOV TX3G）包序列。
pub fn encode_cues_for_mov_text(
    cues: &[SubtitleCue],
    clip_start_us: i64,
    clip_end_us: Option<i64>,
) -> Result<Vec<EncodedSubtitlePacket>, ToolboxError> {
    let mut texts: Vec<String> = Vec::new();
    let mut events: Vec<(i64, bool, usize)> = Vec::new();
    for cue in cues {
        let Some((s, e)) = clip_cue_window(cue.start_us, cue.end_us, clip_start_us, clip_end_us)
        else {
            continue;
        };
        let plain = strip_vtt_tags(&cue.text).trim().to_owned();
        if plain.is_empty() || e <= s {
            continue;
        }
        let id = texts.len();
        texts.push(plain);
        events.push((s, true, id));
        events.push((e, false, id));
    }
    events.sort_unstable_by_key(|&(t, is_start, id)| (t, is_start, id));

    let mut active: BTreeMap<usize, &str> = BTreeMap::new();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < events.len() {
        let t = events[i].0;
        while i < events.len() && events[i].0 == t {
            let (_, is_start, id) = events[i];
            if is_start {
                active.insert(id, texts[id].as_str());
            } else {
                active.remove(&id);
            }
            i += 1;
        }
        if i < events.len() && !active.is_empty() {
            let next_t = events[i].0;
            if next_t > t {
                let merged: Vec<&str> = active.values().copied().collect();
                let data = encode_mov_text_packet(&merged.join("\n"))?;
                out.push(EncodedSubtitlePacket {
                    start_us: t,
                    duration_us: next_t - t,
                    data,
                });
            }
        }
    }
    Ok(out)
}

fn clip_cue_window(
    start_us: i64,
    end_us: i64,
    clip_start_us: i64,
    clip_end_us: Option<i64>,
) -> Option<(i64, i64)> {
    let clipped_start = start_us.max(clip_start_us);
    let clipped_end = match clip_end_us {
        Some(limit) => end_us.min(limit),
        None => end_us,
    };
    if clipped_end <= clipped_start {
        return None;
    }
    // 毫秒对齐（避免 Matroska/mov_text 1ms 时间基舍入出 0 长度）
    let s = ((clipped_start - clip_start_us) / 1000) * 1000;
    let e = ((clipped_end - clip_start_us) / 1000) * 1000;
    if e <= s { None } else { Some((s, e)) }
}

/// 将单条用户输入的 `HH:MM:SS(.mmm)` 或 `MM:SS` 或纯秒数解析为微秒。
pub fn parse_user_timestamp_us(raw: &str) -> Result<i64, ToolboxError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ToolboxError::InvalidInput("时间戳为空".to_owned()));
    }
    if trimmed.contains(':') {
        parse_hms_timestamp(trimmed).ok_or_else(|| {
            ToolboxError::InvalidInput(format!("无法解析时间戳「{trimmed}」，请使用 HH:MM:SS 格式"))
        })
    } else {
        let secs: f64 = trimmed
            .parse()
            .map_err(|_| ToolboxError::InvalidInput(format!("无法解析秒数「{trimmed}」")))?;
        if !secs.is_finite() || secs < 0.0 {
            return Err(ToolboxError::InvalidInput(format!(
                "时间戳必须为非负数值：{trimmed}"
            )));
        }
        Ok((secs * 1_000_000.0).round() as i64)
    }
}

/// 将微秒格式化为 `HH:MM:SS.mmm`。
pub fn format_timestamp_us(us: i64) -> String {
    let non_neg = us.max(0);
    let total_ms = non_neg / 1000;
    let ms = total_ms % 1000;
    let total_secs = total_ms / 1000;
    let secs = total_secs % 60;
    let mins = (total_secs / 60) % 60;
    let hours = total_secs / 3600;
    if ms == 0 {
        format!("{hours:02}:{mins:02}:{secs:02}")
    } else {
        format!("{hours:02}:{mins:02}:{secs:02}.{ms:03}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_srt_vtt_ass_and_encodes_mov_text_without_overlap() {
        let srt = "1\n00:00:01,000 --> 00:00:04,000\n第一行\n\n2\n00:00:02,500 --> 00:00:05,000\n第二行\n";
        let parsed = parse_srt(srt).expect("解析 SRT");
        assert_eq!(parsed.cues.len(), 2);
        let mov = encode_cues_for_mov_text(&parsed.cues, 0, None).expect("转 mov_text");
        assert_eq!(mov.len(), 3);
        assert_eq!(
            decode_mov_text_packet(&mov[0].data).as_deref(),
            Some("第一行")
        );
        assert_eq!(
            decode_mov_text_packet(&mov[1].data).as_deref(),
            Some("第一行\n第二行")
        );
        assert_eq!(
            decode_mov_text_packet(&mov[2].data).as_deref(),
            Some("第二行")
        );

        let vtt = "WEBVTT\n\n00:00:01.200 --> 00:00:03.400\n<i>Hello</i> world\n";
        let parsed_vtt = parse_vtt(vtt).expect("解析 VTT");
        assert_eq!(parsed_vtt.cues[0].text, "Hello world");

        let ass = "[Script Info]\nTitle: Demo\n\n[V4+ Styles]\nFormat: Name, Fontname\nStyle: Default,Arial\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.50,0:00:03.00,Default,,0,0,0,,{\\an8}你好\\N世界\n";
        let parsed_ass = parse_ass(ass).expect("解析 ASS");
        assert_eq!(parsed_ass.cues.len(), 1);
        assert_eq!(parsed_ass.cues[0].text, "你好\n世界");
        assert!(parsed_ass.ass_header.is_some());
    }
}
