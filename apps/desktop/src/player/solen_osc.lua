-- Solen 内置无边框全格式播放器皮肤（单光源双主题：日蚀 Eclipse / 血月 BloodMoon）
-- 严格禁用 LuaJIT 运行时 JIT 内存分配，确保 macOS Hardened Runtime 下零风险稳定执行。
if jit and jit.off then
    jit.off()
end

local mp = require("mp")
local assdraw = require("mp.assdraw")
local options = require("mp.options")
local msg = require("mp.msg")

local opts = {
    theme = "eclipse",
    lang = "zh-Hans",
    title = "",
}
options.read_options(opts, "solen")

-- ============================================================================
-- 双主题色板（精确对齐 apps/desktop/src/theme.rs，ASS 颜色为 BBGGRR 十六进制）
-- ============================================================================
local THEMES = {
    eclipse = {
        bg = "0A0604",          -- #04060A
        moon = "060302",        -- #020306
        panel = "110B07",       -- 深空蓝黑控制舱底
        surface = "1E150F",     -- 胶囊静息底
        ink = "F6F1EE",         -- #EEF1F6
        accent = "F5E75B",      -- #5BE7F5
        deep = "FF603A",        -- #3A60FF
        core = "FFF9E4",        -- #E4F9FF
        on = "1A1404",          -- #04141A
        warn = "60ACFF",        -- #FFAC60
        danger = "6A62FF",      -- #FF626A
    },
    blood_moon = {
        bg = "040509",          -- #090504
        moon = "020305",        -- #050302
        panel = "090B14",       -- 暖炭黑控制舱底
        surface = "141826",     -- 暖褐胶囊静息底
        ink = "EAF0F7",         -- #F7F0EA
        accent = "4A7CFF",      -- #FF7C4A
        deep = "1222C4",        -- #C42212
        core = "B8E4FF",        -- #FFE4B8
        on = "040A20",          -- #200A04
        warn = "70D8FF",        -- #FFD870
        danger = "9C60FF",      -- #FF609C
    },
}

local STRINGS = {
    ["zh-Hans"] = {
        buffering = "正在缓冲…",
        pin = "置顶",
        pinned = "已置顶",
        unpinned = "取消置顶",
        sub_off = "字幕 · 关",
        sub_none = "无字幕",
        audio = "音轨",
        audio_off = "音轨 · 关",
        audio_none = "无音轨",
        mute = "静音",
        unmute = "取消静音",
        volume = "音量",
        speed = "倍速",
        fullscreen = "全屏",
        windowed = "退出全屏",
        seek_back = "快退",
        seek_fwd = "快进",
        no_title = "Solen 播放器",
    },
    ["zh-Hant"] = {
        buffering = "正在緩衝…",
        pin = "置頂",
        pinned = "已置頂",
        unpinned = "取消置頂",
        sub_off = "字幕 · 關",
        sub_none = "無字幕",
        audio = "音軌",
        audio_off = "音軌 · 關",
        audio_none = "無音軌",
        mute = "靜音",
        unmute = "取消靜音",
        volume = "音量",
        speed = "倍速",
        fullscreen = "全螢幕",
        windowed = "結束全螢幕",
        seek_back = "倒轉",
        seek_fwd = "快轉",
        no_title = "Solen 播放器",
    },
    ["en"] = {
        buffering = "Buffering…",
        pin = "Pin",
        pinned = "Pinned on top",
        unpinned = "Unpinned",
        sub_off = "Sub · Off",
        sub_none = "No sub",
        audio = "Audio",
        audio_off = "Audio · Off",
        audio_none = "No audio",
        mute = "Muted",
        unmute = "Unmuted",
        volume = "Volume",
        speed = "Speed",
        fullscreen = "Fullscreen",
        windowed = "Windowed",
        seek_back = "Back",
        seek_fwd = "Forward",
        no_title = "Solen Player",
    },
}

local SPEEDS = { 0.75, 1.0, 1.25, 1.5, 2.0 }

-- ============================================================================
-- 运行时状态
-- ============================================================================
local state = {
    theme_name = (opts.theme == "blood_moon") and "blood_moon" or "eclipse",
    lang = STRINGS[opts.lang] and opts.lang or "zh-Hans",
    custom_title = opts.title or "",

    -- 虚拟画布坐标系（高度锁定 720，宽度随窗口宽高比自适应）
    vw = 1280,
    vh = 720,
    osd_w = 1280,
    osd_h = 720,

    -- 播放状态
    paused = false,
    time_pos = 0,
    duration = 0,
    volume = 100,
    mute = false,
    speed = 1.0,
    ontop = false,
    fullscreen = false,
    buffering = false,
    eof = false,
    media_title = "",
    video_h = 0,
    video_codec = "",
    audio_tracks = {},
    sub_tracks = {},
    aid = nil,
    sid = nil,
    cache_ranges = {},

    -- 交互与动效
    visible = true,
    ui_alpha = 1.0,      -- 0.0 (隐) ~ 1.0 (显)
    ui_target = 1.0,
    last_activity = mp.get_time(),
    mouse_x = -1,
    mouse_y = -1,
    mouse_in_window = false,
    hover_id = nil,
    dragging = nil,      -- "seek" | "vol" | nil
    drag_seek_pct = nil,
    hover_seek_pct = nil,

    -- 轻提示 Toast
    toast_text = nil,
    toast_until = 0,

    -- 控制区命中表
    hitboxes = {},
    deck_rect = nil,
    topbar_h = 64,
    focus_pulse = false,
    dirty = true,
}

local overlay = mp.create_osd_overlay("ass-events")

local function T()
    return THEMES[state.theme_name] or THEMES.eclipse
end

local function S()
    return STRINGS[state.lang] or STRINGS["zh-Hans"]
end

local function clamp(v, lo, hi)
    if v < lo then return lo end
    if v > hi then return hi end
    return v
end

-- 将 0..1 不透明度（乘以全局 ui_alpha）转为 ASS 两位十六进制（00=不透明，FF=透明）
local function ass_alpha(opacity, scale)
    local eff = clamp(opacity * (scale or 1.0), 0.0, 1.0)
    local inv = math.floor((1.0 - eff) * 255 + 0.5)
    return string.format("&H%02X&", clamp(inv, 0, 255))
end

local function ass_escape(str)
    if not str then return "" end
    str = tostring(str)
    -- 按 libass 规范在反斜杠后插入零宽字符，避免 \N / \n / \h 被解析为强制换行或空白控制符
    str = str:gsub("\\", "\\\239\187\191")
    str = str:gsub("{", "\\{")
    str = str:gsub("}", "\\}")
    str = str:gsub("\n", " ")
    str = str:gsub("\r", "")
    return str
end

local function utf8_truncate(str, max_chars)
    if not str or str == "" then return "" end
    local chars = {}
    for c in str:gmatch("[%z\1-\127\194-\244][\128-\191]*") do
        chars[#chars + 1] = c
    end
    if #chars <= max_chars then
        return str
    end
    return table.concat(chars, "", 1, math.max(1, max_chars - 1)) .. "…"
end

local function format_time(sec)
    if not sec or sec < 0 or sec ~= sec then
        return "00:00"
    end
    local total = math.floor(sec + 0.5)
    local h = math.floor(total / 3600)
    local m = math.floor((total % 3600) / 60)
    local s = total % 60
    if h > 0 then
        return string.format("%02d:%02d:%02d", h, m, s)
    end
    return string.format("%02d:%02d", m, s)
end

local function format_speed(spd)
    local rounded = math.floor(spd * 100 + 0.5) / 100
    if rounded == math.floor(rounded) then
        return string.format("%.1f×", rounded)
    elseif (rounded * 10) == math.floor(rounded * 10) then
        return string.format("%.1f×", rounded)
    else
        return string.format("%.2f×", rounded)
    end
end

local function show_toast(text)
    state.toast_text = text
    state.toast_until = mp.get_time() + 1.35
    state.dirty = true
end

local function wake_ui()
    state.last_activity = mp.get_time()
    state.ui_target = 1.0
    state.dirty = true
end

-- ============================================================================
-- 矢量绘制辅助（mp.assdraw）
-- ============================================================================
local function new_elem(events, x, y, color, opacity, alpha_scale, align)
    local a = align or 7
    local header = string.format(
        "{\\an%d\\pos(%.2f,%.2f)\\bord0\\shad0\\1c&H%s&\\1a%s}",
        a, x, y, color, ass_alpha(opacity, alpha_scale)
    )
    return header
end

local function push_draw(events, x, y, color, opacity, scale, draw_fn)
    local d = assdraw.ass_new()
    d:draw_start()
    draw_fn(d)
    d:draw_stop()
    events[#events + 1] = new_elem(events, x, y, color, opacity, scale, 7) .. d.text
end

local function push_round_rect(events, x, y, w, h, r, color, opacity, scale)
    if w <= 0 or h <= 0 then return end
    local rad = math.min(r, w / 2, h / 2)
    push_draw(events, x, y, color, opacity, scale, function(d)
        d:round_rect_cw(0, 0, w, h, rad)
    end)
end

-- 绘制 1px 圆角边框（外框顺时针 + 内框逆时针挖空）
local function push_round_border(events, x, y, w, h, r, thickness, color, opacity, scale)
    if w <= thickness * 2 or h <= thickness * 2 then return end
    local rad = math.min(r, w / 2, h / 2)
    local irad = math.max(0, rad - thickness)
    push_draw(events, x, y, color, opacity, scale, function(d)
        d:round_rect_cw(0, 0, w, h, rad)
        d:round_rect_ccw(thickness, thickness, w - thickness, h - thickness, irad)
    end)
end

local function push_circle(events, cx, cy, r, color, opacity, scale)
    local c = 0.55228475 * r
    push_draw(events, cx, cy, color, opacity, scale, function(d)
        d:move_to(0, -r)
        d:bezier_curve(c, -r, r, -c, r, 0)
        d:bezier_curve(r, c, c, r, 0, r)
        d:bezier_curve(-c, r, -r, c, -r, 0)
        d:bezier_curve(-r, -c, -c, -r, 0, -r)
    end)
end

local function push_ring(events, cx, cy, r_out, r_in, color, opacity, scale)
    local co = 0.55228475 * r_out
    local ci = 0.55228475 * r_in
    push_draw(events, cx, cy, color, opacity, scale, function(d)
        -- 外圈顺时针
        d:move_to(0, -r_out)
        d:bezier_curve(co, -r_out, r_out, -co, r_out, 0)
        d:bezier_curve(r_out, co, co, r_out, 0, r_out)
        d:bezier_curve(-co, r_out, -r_out, co, -r_out, 0)
        d:bezier_curve(-r_out, -co, -co, -r_out, 0, -r_out)
        -- 内圈逆时针挖空
        d:move_to(0, -r_in)
        d:bezier_curve(-ci, -r_in, -r_in, -ci, -r_in, 0)
        d:bezier_curve(-r_in, ci, -ci, r_in, 0, r_in)
        d:bezier_curve(ci, r_in, r_in, ci, r_in, 0)
        d:bezier_curve(r_in, -ci, ci, -r_in, 0, -r_in)
    end)
end

local function push_text(events, x, y, text, size, color, opacity, scale, align, bold, mono)
    local font = mono and "monospace" or "sans-serif"
    local b = bold and "\\b1" or "\\b0"
    events[#events + 1] = string.format(
        "{\\an%d\\pos(%.2f,%.2f)\\fn%s\\fs%.1f%s\\bord0\\shad0\\1c&H%s&\\1a%s}%s",
        align or 7,
        x, y,
        font,
        size,
        b,
        color,
        ass_alpha(opacity, scale),
        ass_escape(text)
    )
end

-- 绘制一条给定粗细的线段（用矩形或四边形）
local function draw_segment(d, x1, y1, x2, y2, w)
    local dx = x2 - x1
    local dy = y2 - y1
    local len = math.sqrt(dx * dx + dy * dy)
    if len < 0.001 then return end
    local nx = -dy / len * (w / 2)
    local ny = dx / len * (w / 2)
    d:move_to(x1 + nx, y1 + ny)
    d:line_to(x2 + nx, y2 + ny)
    d:line_to(x2 - nx, y2 - ny)
    d:line_to(x1 - nx, y1 - ny)
end

-- ============================================================================
-- 精细矢量图标绘制（全部相对中心点 cx, cy）
-- ============================================================================
local function draw_solen_mark(events, cx, cy, scale)
    local th = T()
    -- 外层柔和深光晕环
    push_ring(events, cx, cy, 10.5, 6.8, th.deep, 0.50, scale)
    -- 日蚀主色光环
    push_ring(events, cx, cy, 9.2, 7.0, th.accent, 0.96, scale)
    -- 深邃月芯
    push_circle(events, cx, cy, 6.8, th.moon, 0.96, scale)
    -- 右上单一光源光芯点
    push_circle(events, cx + 5.6, cy - 5.6, 2.0, th.core, 0.98, scale)
end

local function draw_play_icon(events, cx, cy, color, opacity, scale)
    push_draw(events, cx, cy, color, opacity, scale, function(d)
        -- 视觉重心略右移 1.2px
        d:move_to(-4.5, -7.2)
        d:line_to(7.2, 0)
        d:line_to(-4.5, 7.2)
    end)
end

local function draw_pause_icon(events, cx, cy, color, opacity, scale)
    push_draw(events, cx, cy, color, opacity, scale, function(d)
        d:round_rect_cw(-5.8, -6.8, -1.6, 6.8, 1.4)
        d:round_rect_cw(1.6, -6.8, 5.8, 6.8, 1.4)
    end)
end

local function draw_skip_icon(events, cx, cy, forward, color, opacity, scale)
    -- 双三角快进/快退符号，干净极简（比细小圆弧+小字在各 DPI 下更锐利高级）
    local dir = forward and 1 or -1
    push_draw(events, cx, cy, color, opacity, scale, function(d)
        -- 前三角
        d:move_to(-6.2 * dir, -5.2)
        d:line_to(0.4 * dir, 0)
        d:line_to(-6.2 * dir, 5.2)
        -- 后三角
        d:move_to(0.4 * dir, -5.2)
        d:line_to(7.0 * dir, 0)
        d:line_to(0.4 * dir, 5.2)
    end)
end

local function draw_volume_icon(events, cx, cy, muted, vol, color, opacity, scale)
    push_draw(events, cx, cy, color, opacity, scale, function(d)
        -- 扬声器主体
        d:move_to(-7.5, -2.6)
        d:line_to(-4.0, -2.6)
        d:line_to(0.4, -6.4)
        d:line_to(0.4, 6.4)
        d:line_to(-4.0, 2.6)
        d:line_to(-7.5, 2.6)
        if muted or vol <= 0 then
            draw_segment(d, 2.8, -3.5, 8.2, 3.5, 1.6)
            draw_segment(d, 8.2, -3.5, 2.8, 3.5, 1.6)
        else
            -- 第一道声波
            draw_segment(d, 2.8, -3.0, 4.4, 0, 1.5)
            draw_segment(d, 4.4, 0, 2.8, 3.0, 1.5)
            if vol > 45 then
                -- 第二道声波
                draw_segment(d, 5.5, -5.2, 7.8, 0, 1.5)
                draw_segment(d, 7.8, 0, 5.5, 5.2, 1.5)
            end
        end
    end)
end

local function draw_pin_icon(events, cx, cy, active, color, opacity, scale)
    push_draw(events, cx, cy, color, opacity, scale, function(d)
        -- 极简现代图钉
        d:round_rect_cw(-4.2, -6.2, 4.2, -4.4, 0.8)
        d:move_to(-2.6, -4.4)
        d:line_to(2.6, -4.4)
        d:line_to(4.6, 0.4)
        d:line_to(-4.6, 0.4)
        d:round_rect_cw(-5.4, 0.2, 5.4, 2.0, 0.8)
        d:move_to(-0.9, 2.0)
        d:line_to(0.9, 2.0)
        d:line_to(0, 6.8)
    end)
    if active then
        push_circle(events, cx + 6.5, cy - 6.0, 2.1, T().core, 0.95, scale)
    end
end

local function draw_minimize_icon(events, cx, cy, color, opacity, scale)
    push_draw(events, cx, cy, color, opacity, scale, function(d)
        d:round_rect_cw(-5.6, -0.85, 5.6, 0.85, 0.8)
    end)
end

local function draw_close_icon(events, cx, cy, color, opacity, scale)
    push_draw(events, cx, cy, color, opacity, scale, function(d)
        draw_segment(d, -4.8, -4.8, 4.8, 4.8, 1.65)
        draw_segment(d, 4.8, -4.8, -4.8, 4.8, 1.65)
    end)
end

local function draw_fullscreen_icon(events, cx, cy, is_fs, color, opacity, scale)
    push_draw(events, cx, cy, color, opacity, scale, function(d)
        local t = 1.6
        if not is_fs then
            -- 四角向外
            d:rect_cw(-6.2, -5.0, -1.8, -5.0 + t)
            d:rect_cw(-6.2, -5.0, -6.2 + t, -1.2)
            d:rect_cw(1.8, -5.0, 6.2, -5.0 + t)
            d:rect_cw(6.2 - t, -5.0, 6.2, -1.2)
            d:rect_cw(-6.2, 5.0 - t, -1.8, 5.0)
            d:rect_cw(-6.2, 1.2, -6.2 + t, 5.0)
            d:rect_cw(1.8, 5.0 - t, 6.2, 5.0)
            d:rect_cw(6.2 - t, 1.2, 6.2, 5.0)
        else
            -- 四角向内
            d:rect_cw(-6.2, -2.0, -2.0, -2.0 + t)
            d:rect_cw(-2.0 - t, -5.5, -2.0, -2.0 + t)
            d:rect_cw(2.0, -2.0, 6.2, -2.0 + t)
            d:rect_cw(2.0, -5.5, 2.0 + t, -2.0 + t)
            d:rect_cw(-6.2, 2.0 - t, -2.0, 2.0)
            d:rect_cw(-2.0 - t, 2.0 - t, -2.0, 5.5)
            d:rect_cw(2.0, 2.0 - t, 6.2, 2.0)
            d:rect_cw(2.0, 2.0 - t, 2.0 + t, 5.5)
        end
    end)
end

-- ============================================================================
-- 轨道标签计算
-- ============================================================================
local function friendly_lang(code)
    if not code or code == "" then return nil end
    local lc = string.lower(code)
    if lc == "chi" or lc == "zho" or lc == "zh" or lc:sub(1, 3) == "zh-" or lc:sub(1, 3) == "zh_" then
        return (state.lang == "en") and "ZH" or "中文"
    elseif lc == "eng" or lc == "en" then
        return "EN"
    elseif lc == "jpn" or lc == "ja" then
        return (state.lang == "en") and "JA" or "日"
    elseif lc == "kor" or lc == "ko" then
        return (state.lang == "en") and "KO" or "韩"
    end
    return string.upper(code:sub(1, 3))
end

local function current_audio_label()
    local tracks = state.audio_tracks
    if #tracks == 0 then
        return S().audio_none, false
    end
    local idx = 0
    local cur = nil
    for i, tr in ipairs(tracks) do
        if tr.selected then
            idx = i
            cur = tr
            break
        end
    end
    if not cur then
        return S().audio_off, false
    end
    local tag = friendly_lang(cur.lang)
    if not tag then
        if cur.codec and cur.codec ~= "" then
            tag = string.upper(cur.codec:sub(1, 4))
        else
            tag = "#" .. tostring(idx)
        end
    end
    if #tracks > 1 then
        return string.format("%s · %s %d/%d", S().audio, tag, idx, #tracks), true
    end
    return S().audio .. " · " .. tag, false
end

local function current_sub_label()
    local tracks = state.sub_tracks
    if #tracks == 0 then
        return S().sub_none, false
    end
    local idx = 0
    local cur = nil
    for i, tr in ipairs(tracks) do
        if tr.selected then
            idx = i
            cur = tr
            break
        end
    end
    if not cur then
        return S().sub_off, false
    end
    local tag = friendly_lang(cur.lang) or ("#" .. tostring(idx))
    local prefix = (state.lang == "en") and "Sub" or "字幕"
    if #tracks > 1 then
        return string.format("%s · %s %d/%d", prefix, tag, idx, #tracks), true
    end
    return prefix .. " · " .. tag, true
end

local function display_title()
    if state.custom_title and state.custom_title ~= "" then
        return state.custom_title
    end
    if state.media_title and state.media_title ~= "" then
        return state.media_title
    end
    return S().no_title
end

local function media_spec_badge()
    local parts = {}
    if state.video_h and state.video_h > 0 then
        parts[#parts + 1] = tostring(math.floor(state.video_h)) .. "p"
    end
    if state.video_codec and state.video_codec ~= "" then
        local c = string.upper(state.video_codec)
        if c == "H264" then c = "H.264"
        elseif c == "HEVC" or c == "H265" then c = "HEVC"
        elseif c == "AV1" then c = "AV1"
        elseif c == "VP9" then c = "VP9"
        end
        parts[#parts + 1] = c
    end
    return table.concat(parts, " · ")
end

local function estimate_pill_width(label)
    -- 按 UTF-8 字符区分宽窄估算胶囊宽，确保留足左右内边距
    local units = 0
    for c in label:gmatch("[%z\1-\127\194-\244][\128-\191]*") do
        if #c > 1 then
            units = units + 1.85
        else
            units = units + 1.0
        end
    end
    return math.max(54, math.floor(units * 7.2 + 22))
end

-- ============================================================================
-- 主渲染管线
-- ============================================================================
local function render()
    state.dirty = false
    local th = T()
    local vw, vh = state.vw, state.vh
    local events = {}
    local hitboxes = {}

    local ui_a = state.ui_alpha
    local now = mp.get_time()

    -- 1. 渐隐顶栏（柔和多层暗渐变 + Solen 标志 + 标题 + 媒体规格 + 窗控）
    if ui_a > 0.01 then
        -- 8 层极微幅阶梯暗渐隐，视觉上与视频画面浑然一体无横条分界
        push_round_rect(events, 0, 0, vw, 112, 0, th.bg, 0.04, ui_a)
        push_round_rect(events, 0, 0, vw, 96, 0, th.bg, 0.05, ui_a)
        push_round_rect(events, 0, 0, vw, 82, 0, th.bg, 0.06, ui_a)
        push_round_rect(events, 0, 0, vw, 68, 0, th.bg, 0.08, ui_a)
        push_round_rect(events, 0, 0, vw, 54, 0, th.bg, 0.09, ui_a)
        push_round_rect(events, 0, 0, vw, 40, 0, th.bg, 0.10, ui_a)
        push_round_rect(events, 0, 0, vw, 26, 0, th.bg, 0.11, ui_a)

        -- 左上 Solen 日蚀徽标
        local mark_cx, mark_cy = 34, 30
        draw_solen_mark(events, mark_cx, mark_cy, ui_a)

        -- 视频标题与技术规格徽章
        local badge = media_spec_badge()
        local right_controls_w = 132
        local max_title_chars = math.max(18, math.floor((vw - 90 - right_controls_w - (badge ~= "" and 110 or 0)) / 10.5))
        local title_txt = utf8_truncate(display_title(), max_title_chars)
        push_text(events, 56, 30, title_txt, 17.5, th.ink, 0.94, ui_a, 4, true, false)

        if badge ~= "" and vw >= 720 then
            local badge_w = estimate_pill_width(badge) - 4
            local badge_x = vw - right_controls_w - badge_w - 16
            push_round_rect(events, badge_x, 19, badge_w, 22, 6, th.panel, 0.72, ui_a)
            push_round_border(events, badge_x, 19, badge_w, 22, 6, 1, th.ink, 0.14, ui_a)
            push_text(events, badge_x + badge_w / 2, 30, badge, 12.0, th.ink, 0.68, ui_a, 5, false, true)
        end

        -- 右上无边框窗控（置顶 / 最小化 / 关闭）
        local btn_s = 30
        local btn_gap = 8
        local close_x = vw - 20 - btn_s
        local min_x = close_x - btn_gap - btn_s
        local pin_x = min_x - btn_gap - btn_s
        local top_y = 15

        local function draw_win_btn(id, x, active, is_close, draw_fn)
            local hovered = (state.hover_id == id)
            local bg_col = th.panel
            local bg_op = 0.52
            local border_col = th.ink
            local border_op = 0.12
            local icon_col = th.ink
            local icon_op = 0.82
            if is_close and hovered then
                bg_col = th.danger
                bg_op = 0.88
                border_col = th.danger
                border_op = 0.95
                icon_col = th.on
                icon_op = 0.98
            elseif active then
                bg_col = th.accent
                bg_op = hovered and 0.24 or 0.16
                border_col = th.accent
                border_op = 0.68
                icon_col = th.accent
                icon_op = 0.98
            elseif hovered then
                bg_col = th.ink
                bg_op = 0.14
                border_col = th.ink
                border_op = 0.24
                icon_col = th.ink
                icon_op = 0.98
            end
            push_round_rect(events, x, top_y, btn_s, btn_s, 8, bg_col, bg_op, ui_a)
            push_round_border(events, x, top_y, btn_s, btn_s, 8, 1, border_col, border_op, ui_a)
            draw_fn(x + btn_s / 2, top_y + btn_s / 2, icon_col, icon_op)
            hitboxes[#hitboxes + 1] = { id = id, x1 = x, y1 = top_y, x2 = x + btn_s, y2 = top_y + btn_s }
        end

        draw_win_btn("win-pin", pin_x, state.ontop, false, function(cx, cy, c, o)
            draw_pin_icon(events, cx, cy, state.ontop, c, o, ui_a)
        end)
        draw_win_btn("win-min", min_x, false, false, function(cx, cy, c, o)
            draw_minimize_icon(events, cx, cy, c, o, ui_a)
        end)
        draw_win_btn("win-close", close_x, false, true, function(cx, cy, c, o)
            draw_close_icon(events, cx, cy, c, o, ui_a)
        end)
    end

    -- 2. 底部悬浮暗黑圆角控制舱（Floating Deck）
    if ui_a > 0.01 then
        local margin_x = 24
        local margin_b = 20
        local deck_w = math.min(vw - margin_x * 2, 860)
        deck_w = math.max(deck_w, math.min(vw - 16, 420))
        local deck_h = 96
        local deck_x = math.floor((vw - deck_w) / 2)
        local deck_y = vh - margin_b - deck_h
        local deck_r = 14
        state.deck_rect = { x1 = deck_x, y1 = deck_y, x2 = deck_x + deck_w, y2 = deck_y + deck_h }

        -- 柔和底部托底阴影（无彩色外发光，严格遵循单光源克制）
        push_round_rect(events, deck_x - 1, deck_y + 2, deck_w + 2, deck_h + 2, deck_r + 1, th.bg, 0.48, ui_a)
        -- 暗色半透明材质底板
        push_round_rect(events, deck_x, deck_y, deck_w, deck_h, deck_r, th.panel, 0.90, ui_a)
        -- 1px 精致外描边
        push_round_border(events, deck_x, deck_y, deck_w, deck_h, deck_r, 1, th.ink, 0.15, ui_a)
        -- 顶部单一光源受光细边（多层对称淡入至中心光芯，无生硬截断感）
        push_round_rect(events, deck_x + 22, deck_y + 1, deck_w - 44, 1.0, 0.5, th.ink, 0.14, ui_a)
        push_round_rect(events, deck_x + deck_w * 0.12, deck_y + 1, deck_w * 0.76, 1.0, 0.5, th.accent, 0.18, ui_a)
        push_round_rect(events, deck_x + deck_w * 0.24, deck_y + 1, deck_w * 0.52, 1.0, 0.5, th.accent, 0.24, ui_a)
        push_round_rect(events, deck_x + deck_w * 0.36, deck_y + 1, deck_w * 0.28, 1.0, 0.5, th.core, 0.30, ui_a)

        -- --------------------------------------------------------------------
        -- 2A. 单色光感进度轨（上层）
        -- --------------------------------------------------------------------
        local bar_x = deck_x + 22
        local bar_w = deck_w - 44
        local bar_cy = deck_y + 24
        local seek_active = (state.hover_id == "seek" or state.dragging == "seek")
        local bar_h = seek_active and 6.0 or 4.2
        local bar_y = bar_cy - bar_h / 2
        local bar_r = bar_h / 2

        -- 命中热区（高 22px 易于点选拖拽）
        hitboxes[#hitboxes + 1] = {
            id = "seek",
            x1 = bar_x - 4,
            y1 = bar_cy - 11,
            x2 = bar_x + bar_w + 4,
            y2 = bar_cy + 11,
        }

        -- 未缓冲底槽
        push_round_rect(events, bar_x, bar_y, bar_w, bar_h, bar_r, th.ink, 0.14, ui_a)

        -- 已缓冲区间段（从 demuxer-cache-state 绘制）
        if state.duration and state.duration > 0 and #state.cache_ranges > 0 then
            for _, rg in ipairs(state.cache_ranges) do
                local s_pct = clamp((rg.start or 0) / state.duration, 0, 1)
                local e_pct = clamp((rg["end"] or 0) / state.duration, 0, 1)
                if e_pct > s_pct then
                    local rx = bar_x + s_pct * bar_w
                    local rw = (e_pct - s_pct) * bar_w
                    push_round_rect(events, rx, bar_y, rw, bar_h, bar_r, th.ink, 0.30, ui_a)
                end
            end
        end

        -- 已播放主色光带
        local pct = 0
        if state.dragging == "seek" and state.drag_seek_pct then
            pct = state.drag_seek_pct
        elseif state.duration and state.duration > 0 then
            pct = clamp((state.time_pos or 0) / state.duration, 0, 1)
        end
        local played_w = pct * bar_w
        if played_w > 0.5 then
            push_round_rect(events, bar_x, bar_y, played_w, bar_h, bar_r, th.accent, 0.96, ui_a)
            -- 前沿 core 亮芯尾焰
            local flare_w = math.min(played_w, 22)
            push_round_rect(events, bar_x + played_w - flare_w, bar_y, flare_w, bar_h, bar_r, th.core, 0.42, ui_a)
        end

        -- 前沿高光圆点（始终保留精致微点，悬停/拖拽时放大）
        local knob_x = bar_x + played_w
        local knob_r = seek_active and 6.2 or 4.0
        push_circle(events, knob_x, bar_cy, knob_r + 1.4, th.panel, 0.92, ui_a)
        push_circle(events, knob_x, bar_cy, knob_r, th.core, 0.98, ui_a)
        if not seek_active then
            push_circle(events, knob_x, bar_cy, 2.2, th.accent, 0.90, ui_a)
        end

        -- 鼠标悬停/拖拽时间预览气泡
        local preview_pct = (state.dragging == "seek" and state.drag_seek_pct) or (state.hover_id == "seek" and state.hover_seek_pct)
        if preview_pct and state.duration and state.duration > 0 then
            local preview_t = format_time(preview_pct * state.duration)
            local tip_w = (#preview_t > 5) and 76 or 58
            local tip_h = 26
            local tip_x = clamp(bar_x + preview_pct * bar_w - tip_w / 2, deck_x + 10, deck_x + deck_w - tip_w - 10)
            local tip_y = deck_y - tip_h - 8
            push_round_rect(events, tip_x, tip_y, tip_w, tip_h, 7, th.panel, 0.95, ui_a)
            push_round_border(events, tip_x, tip_y, tip_w, tip_h, 7, 1, th.accent, 0.55, ui_a)
            push_text(events, tip_x + tip_w / 2, tip_y + tip_h / 2, preview_t, 13.0, th.ink, 0.96, ui_a, 5, true, true)
        end

        -- --------------------------------------------------------------------
        -- 2B. 下层精密控制行
        -- --------------------------------------------------------------------
        local row_cy = deck_y + 62
        local lx = deck_x + 20

        -- 播放 / 暂停主按钮（36x36 圆角 10）
        local play_s = 36
        local play_x = lx
        local play_y = row_cy - play_s / 2
        local play_hov = (state.hover_id == "play")
        push_round_rect(
            events, play_x, play_y, play_s, play_s, 10,
            play_hov and th.accent or th.surface,
            play_hov and 0.22 or 0.85,
            ui_a
        )
        push_round_border(
            events, play_x, play_y, play_s, play_s, 10, 1,
            play_hov and th.accent or th.ink,
            play_hov and 0.72 or 0.14,
            ui_a
        )
        if state.paused or state.eof then
            draw_play_icon(events, play_x + play_s / 2, row_cy, play_hov and th.core or th.ink, 0.96, ui_a)
        else
            draw_pause_icon(events, play_x + play_s / 2, row_cy, play_hov and th.core or th.ink, 0.96, ui_a)
        end
        hitboxes[#hitboxes + 1] = { id = "play", x1 = play_x, y1 = play_y, x2 = play_x + play_s, y2 = play_y + play_s }
        lx = play_x + play_s + 8

        -- 快退 10s / 快进 10s
        local function draw_icon_btn(id, bx, bw, bh, draw_fn)
            local by = row_cy - bh / 2
            local hov = (state.hover_id == id)
            if hov then
                push_round_rect(events, bx, by, bw, bh, 8, th.ink, 0.11, ui_a)
            end
            draw_fn(bx + bw / 2, row_cy, hov and th.ink or th.ink, hov and 0.98 or 0.74)
            hitboxes[#hitboxes + 1] = { id = id, x1 = bx, y1 = by, x2 = bx + bw, y2 = by + bh }
            return bx + bw
        end

        lx = draw_icon_btn("back10", lx, 30, 30, function(cx, cy, c, o)
            draw_skip_icon(events, cx, cy, false, c, o, ui_a)
        end) + 2
        lx = draw_icon_btn("fwd10", lx, 30, 30, function(cx, cy, c, o)
            draw_skip_icon(events, cx, cy, true, c, o, ui_a)
        end) + 6

        -- 静音图标 + 矢量音量条
        lx = draw_icon_btn("mute", lx, 28, 30, function(cx, cy, c, o)
            draw_volume_icon(events, cx, cy, state.mute, state.volume, c, o, ui_a)
        end) + 4

        local vol_w = (deck_w >= 620) and 62 or 0
        if vol_w > 0 then
            local vol_hov = (state.hover_id == "vol" or state.dragging == "vol")
            local vh_bar = vol_hov and 4.8 or 3.6
            local vy = row_cy - vh_bar / 2
            local v_pct = state.mute and 0 or clamp((state.volume or 0) / 100.0, 0, 1)
            push_round_rect(events, lx, vy, vol_w, vh_bar, vh_bar / 2, th.ink, 0.16, ui_a)
            if v_pct > 0 then
                push_round_rect(events, lx, vy, v_pct * vol_w, vh_bar, vh_bar / 2, th.accent, 0.92, ui_a)
            end
            push_circle(events, lx + v_pct * vol_w, row_cy, vol_hov and 4.6 or 3.4, th.core, 0.96, ui_a)
            hitboxes[#hitboxes + 1] = { id = "vol", x1 = lx - 4, y1 = row_cy - 12, x2 = lx + vol_w + 4, y2 = row_cy + 12 }
            lx = lx + vol_w + 14
        else
            lx = lx + 6
        end

        -- 等宽时间读数（00:14:22 / 01:42:10）
        local cur_sec = (state.dragging == "seek" and state.drag_seek_pct and state.duration > 0)
            and (state.drag_seek_pct * state.duration)
            or (state.time_pos or 0)
        local cur_str = format_time(cur_sec)
        local dur_str = format_time(state.duration)
        push_text(events, lx, row_cy, cur_str, 13.5, th.ink, 0.95, ui_a, 4, true, true)
        local cur_w = #cur_str * 8.1
        push_text(events, lx + cur_w + 5, row_cy, "/", 12.5, th.ink, 0.36, ui_a, 4, false, true)
        push_text(events, lx + cur_w + 16, row_cy, dur_str, 13.5, th.ink, 0.62, ui_a, 4, false, true)

        -- 右侧功能胶囊组（自右向左精准排版，永不与时间重叠）
        local rx = deck_x + deck_w - 18
        local pill_h = 26
        local pill_y = row_cy - pill_h / 2
        local pill_gap = 7

        -- 全屏按钮
        local fs_w = 30
        rx = rx - fs_w
        local fs_hov = (state.hover_id == "fs")
        push_round_rect(
            events, rx, pill_y, fs_w, pill_h, 8,
            state.fullscreen and th.accent or (fs_hov and th.ink or th.surface),
            state.fullscreen and 0.16 or (fs_hov and 0.14 or 0.72),
            ui_a
        )
        push_round_border(
            events, rx, pill_y, fs_w, pill_h, 8, 1,
            state.fullscreen and th.accent or th.ink,
            state.fullscreen and 0.68 or (fs_hov and 0.24 or 0.13),
            ui_a
        )
        draw_fullscreen_icon(
            events, rx + fs_w / 2, row_cy, state.fullscreen,
            state.fullscreen and th.accent or th.ink,
            (state.fullscreen or fs_hov) and 0.98 or 0.80,
            ui_a
        )
        hitboxes[#hitboxes + 1] = { id = "fs", x1 = rx, y1 = pill_y, x2 = rx + fs_w, y2 = pill_y + pill_h }
        rx = rx - pill_gap

        local function draw_pill(id, label, active)
            local pw = estimate_pill_width(label)
            -- 确保不挤占左侧时间读数区域
            if rx - pw < lx + cur_w + 16 + #dur_str * 8.1 + 12 then
                return false
            end
            rx = rx - pw
            local hov = (state.hover_id == id)
            local bg_col = active and th.accent or (hov and th.ink or th.surface)
            local bg_op = active and (hov and 0.24 or 0.15) or (hov and 0.14 or 0.74)
            local bd_col = active and th.accent or th.ink
            local bd_op = active and 0.68 or (hov and 0.26 or 0.13)
            local tx_col = active and th.accent or th.ink
            local tx_op = active and 0.98 or (hov and 0.98 or 0.86)
            push_round_rect(events, rx, pill_y, pw, pill_h, 8, bg_col, bg_op, ui_a)
            push_round_border(events, rx, pill_y, pw, pill_h, 8, 1, bd_col, bd_op, ui_a)
            push_text(events, rx + pw / 2, row_cy, label, 12.8, tx_col, tx_op, ui_a, 5, active, false)
            hitboxes[#hitboxes + 1] = { id = id, x1 = rx, y1 = pill_y, x2 = rx + pw, y2 = pill_y + pill_h }
            rx = rx - pill_gap
            return true
        end

        -- 置顶胶囊
        draw_pill("pin", S().pin, state.ontop)
        -- 字幕胶囊
        local sub_txt, sub_active = current_sub_label()
        draw_pill("sub", sub_txt, sub_active)
        -- 音轨胶囊
        local audio_txt, audio_active = current_audio_label()
        draw_pill("audio", audio_txt, audio_active)
        -- 倍速胶囊
        local speed_active = math.abs((state.speed or 1.0) - 1.0) > 0.01
        draw_pill("speed", format_speed(state.speed or 1.0), speed_active)
    end

    -- 3. 缓冲加载指示胶囊（中央柔和暗色胶囊 + 主题色光点）
    if state.buffering and not state.paused and not state.eof then
        local txt = S().buffering
        local bw = estimate_pill_width(txt) + 28
        local bh = 36
        local bx = math.floor((vw - bw) / 2)
        local by = math.floor(vh / 2 - bh / 2)
        push_round_rect(events, bx, by, bw, bh, 11, th.panel, 0.90, 1.0)
        push_round_border(events, bx, by, bw, bh, 11, 1, th.accent, 0.50, 1.0)
        push_circle(events, bx + 18, by + bh / 2, 4.2, th.accent, 0.95, 1.0)
        push_circle(events, bx + 18, by + bh / 2, 1.8, th.core, 0.98, 1.0)
        push_text(events, bx + 30, by + bh / 2, txt, 13.5, th.ink, 0.94, 1.0, 4, false, false)
    end

    -- 4. 轻量操作反馈 Toast（顶栏下方居中，自动淡出）
    if state.toast_text and now < state.toast_until then
        local rem = state.toast_until - now
        local ta = (rem < 0.25) and (rem / 0.25) or 1.0
        local tw = estimate_pill_width(state.toast_text) + 18
        local th_box = 32
        local tx = math.floor((vw - tw) / 2)
        local ty = 64
        push_round_rect(events, tx, ty, tw, th_box, 10, th.panel, 0.92, ta)
        push_round_border(events, tx, ty, tw, th_box, 10, 1, th.accent, 0.45, ta)
        push_text(events, tx + tw / 2, ty + th_box / 2, state.toast_text, 13.0, th.ink, 0.96, ta, 5, true, false)
    end

    state.hitboxes = hitboxes
    overlay.res_x = vw
    overlay.res_y = vh
    overlay.data = table.concat(events, "\n")
    overlay:update()
end

-- ============================================================================
-- 坐标映射与命中测试
-- ============================================================================
local function mouse_virtual()
    local mx, my = mp.get_mouse_pos()
    if not mx or not my or state.osd_w <= 0 or state.osd_h <= 0 then
        return -1, -1
    end
    return mx * state.vw / state.osd_w, my * state.vh / state.osd_h
end

local function hit_test(vx, vy)
    for i = #state.hitboxes, 1, -1 do
        local b = state.hitboxes[i]
        if vx >= b.x1 and vx <= b.x2 and vy >= b.y1 and vy <= b.y2 then
            return b
        end
    end
    return nil
end

local function is_over_chrome(vx, vy)
    if vy >= 0 and vy <= state.topbar_h then
        return true
    end
    local r = state.deck_rect
    if r and vx >= r.x1 and vx <= r.x2 and vy >= r.y1 and vy <= r.y2 then
        return true
    end
    return false
end

local function seek_pct_from_x(vx)
    local r = state.deck_rect
    if not r then return 0 end
    local bar_x = r.x1 + 22
    local bar_w = (r.x2 - r.x1) - 44
    if bar_w <= 0 then return 0 end
    return clamp((vx - bar_x) / bar_w, 0, 1)
end

local function vol_pct_from_x(vx)
    for _, b in ipairs(state.hitboxes) do
        if b.id == "vol" then
            local x1 = b.x1 + 4
            local w = (b.x2 - 4) - x1
            if w <= 0 then return 1 end
            return clamp((vx - x1) / w, 0, 1)
        end
    end
    return 1
end

-- ============================================================================
-- 播放控制动作
-- ============================================================================
local function cycle_speed()
    local cur = state.speed or 1.0
    local next_spd = SPEEDS[1]
    for i, v in ipairs(SPEEDS) do
        if v > cur + 0.02 then
            next_spd = v
            break
        end
        if i == #SPEEDS then
            next_spd = SPEEDS[1]
        end
    end
    mp.set_property_number("speed", next_spd)
    show_toast(S().speed .. " · " .. format_speed(next_spd))
end

local function step_speed(delta)
    local cur = state.speed or 1.0
    local best_i = 2
    local best_d = 99
    for i, v in ipairs(SPEEDS) do
        local d = math.abs(v - cur)
        if d < best_d then
            best_d = d
            best_i = i
        end
    end
    local next_i = clamp(best_i + delta, 1, #SPEEDS)
    local next_spd = SPEEDS[next_i]
    mp.set_property_number("speed", next_spd)
    show_toast(S().speed .. " · " .. format_speed(next_spd))
end

local function cycle_audio()
    if #state.audio_tracks == 0 then
        show_toast(S().audio_none)
        return
    end
    if #state.audio_tracks == 1 then
        local tr = state.audio_tracks[1]
        local info = (tr.lang and tr.lang ~= "" and string.upper(tr.lang) or "#1")
            .. (tr.codec and tr.codec ~= "" and (" · " .. string.upper(tr.codec)) or "")
        show_toast(S().audio .. " · " .. info)
        return
    end
    mp.commandv("cycle", "audio")
    mp.add_timeout(0.05, function()
        local lbl = current_audio_label()
        show_toast(lbl)
    end)
end

local function cycle_sub()
    if #state.sub_tracks == 0 then
        show_toast(S().sub_none)
        return
    end
    mp.commandv("cycle", "sub")
    mp.add_timeout(0.05, function()
        local lbl = current_sub_label()
        show_toast(lbl)
    end)
end

local function toggle_ontop()
    -- 任何显式置顶切换都取消正在进行的聚焦置顶脉冲，避免回写覆盖用户选择
    state.focus_pulse = false
    local next_val = not state.ontop
    mp.set_property_bool("ontop", next_val)
    show_toast(next_val and S().pinned or S().unpinned)
end

local function toggle_fullscreen()
    local next_val = not state.fullscreen
    mp.set_property_bool("fullscreen", next_val)
    show_toast(next_val and S().fullscreen or S().windowed)
end

local function toggle_pause()
    if state.eof then
        mp.commandv("seek", "0", "absolute")
        mp.set_property_bool("pause", false)
    else
        mp.commandv("cycle", "pause")
    end
end

local function seek_relative(sec)
    mp.commandv("seek", tostring(sec), "relative")
    local sign = (sec >= 0) and "+" or ""
    show_toast((sec >= 0 and S().seek_fwd or S().seek_back) .. " " .. sign .. tostring(sec) .. "s")
    wake_ui()
end

local function adjust_volume(delta)
    local next_vol = clamp((state.volume or 100) + delta, 0, 130)
    mp.set_property_bool("mute", false)
    mp.set_property_number("volume", next_vol)
    show_toast(string.format("%s · %d%%", S().volume, math.floor(next_vol + 0.5)))
    wake_ui()
end

-- ============================================================================
-- 鼠标与键盘事件
-- ============================================================================
local function handle_mouse_move()
    local vx, vy = mouse_virtual()
    state.mouse_x = vx
    state.mouse_y = vy
    state.mouse_in_window = true
    wake_ui()

    if state.dragging == "seek" then
        local pct = seek_pct_from_x(vx)
        state.drag_seek_pct = pct
        if state.duration and state.duration > 0 then
            mp.commandv("seek", string.format("%.4f", pct * 100), "absolute-percent+exact")
        end
        state.dirty = true
        return
    elseif state.dragging == "vol" then
        local vp = vol_pct_from_x(vx)
        mp.set_property_bool("mute", false)
        mp.set_property_number("volume", math.floor(vp * 100 + 0.5))
        state.dirty = true
        return
    end

    local hit = hit_test(vx, vy)
    local next_hover = hit and hit.id or nil
    if next_hover == "seek" then
        state.hover_seek_pct = seek_pct_from_x(vx)
        state.dirty = true
    else
        if state.hover_seek_pct ~= nil then
            state.hover_seek_pct = nil
            state.dirty = true
        end
    end
    if next_hover ~= state.hover_id then
        state.hover_id = next_hover
        state.dirty = true
    end
end

local function handle_mbtn_left(tbl)
    local vx, vy = mouse_virtual()
    state.mouse_x = vx
    state.mouse_y = vy
    wake_ui()

    if tbl.event == "up" or tbl.event == "cancel" then
        if tbl.event == "up" and state.dragging == "seek" and state.drag_seek_pct then
            mp.commandv("seek", string.format("%.4f", state.drag_seek_pct * 100), "absolute-percent+exact")
        end
        state.dragging = nil
        state.drag_seek_pct = nil
        state.dirty = true
        return
    end

    if tbl.event ~= "down" then
        return
    end

    local hit = hit_test(vx, vy)
    if hit then
        local id = hit.id
        if id == "seek" then
            state.dragging = "seek"
            local pct = seek_pct_from_x(vx)
            state.drag_seek_pct = pct
            mp.commandv("seek", string.format("%.4f", pct * 100), "absolute-percent+exact")
        elseif id == "vol" then
            state.dragging = "vol"
            local vp = vol_pct_from_x(vx)
            mp.set_property_bool("mute", false)
            mp.set_property_number("volume", math.floor(vp * 100 + 0.5))
        elseif id == "play" then
            toggle_pause()
        elseif id == "back10" then
            seek_relative(-10)
        elseif id == "fwd10" then
            seek_relative(10)
        elseif id == "mute" then
            local next_m = not state.mute
            mp.set_property_bool("mute", next_m)
            show_toast(next_m and S().mute or S().unmute)
        elseif id == "speed" then
            cycle_speed()
        elseif id == "audio" then
            cycle_audio()
        elseif id == "sub" then
            cycle_sub()
        elseif id == "pin" or id == "win-pin" then
            toggle_ontop()
        elseif id == "fs" then
            toggle_fullscreen()
        elseif id == "win-min" then
            mp.set_property_bool("window-minimized", true)
        elseif id == "win-close" then
            mp.commandv("quit")
        end
        state.dirty = true
        return
    end

    -- 点击顶栏空白处或视频画布空白区域直接拖拽无边框窗口（双击全屏由 MBTN_LEFT_DBL 统一处理）
    if (vy >= 0 and vy <= state.topbar_h) or not is_over_chrome(vx, vy) then
        mp.commandv("begin-window-dragging")
    end
end

mp.add_forced_key_binding("mouse_move", "solen-mouse-move", handle_mouse_move)
mp.add_forced_key_binding("mouse_leave", "solen-mouse-leave", function()
    state.mouse_in_window = false
    state.hover_id = nil
    state.hover_seek_pct = nil
    if not state.dragging then
        state.ui_target = 0.0
    end
    state.dirty = true
end)
mp.add_forced_key_binding("MBTN_LEFT", "solen-mbtn-left", handle_mbtn_left, { complex = true })
mp.add_forced_key_binding("MBTN_LEFT_DBL", "solen-mbtn-dbl", function()
    local vx, vy = mouse_virtual()
    if not hit_test(vx, vy) and not is_over_chrome(vx, vy) then
        toggle_fullscreen()
    end
end)
mp.add_forced_key_binding("WHEEL_UP", "solen-wheel-up", function() adjust_volume(5) end)
mp.add_forced_key_binding("WHEEL_DOWN", "solen-wheel-down", function() adjust_volume(-5) end)

-- 常用快捷键（覆盖 mpv 默认绑定，全部走 Solen 轻提示反馈）
mp.add_forced_key_binding("SPACE", "solen-space", function() toggle_pause(); wake_ui() end)
mp.add_forced_key_binding("LEFT", "solen-left", function() seek_relative(-5) end, { repeatable = true })
mp.add_forced_key_binding("RIGHT", "solen-right", function() seek_relative(5) end, { repeatable = true })
mp.add_forced_key_binding("UP", "solen-up", function() adjust_volume(5) end, { repeatable = true })
mp.add_forced_key_binding("DOWN", "solen-down", function() adjust_volume(-5) end, { repeatable = true })
mp.add_forced_key_binding("f", "solen-fs", toggle_fullscreen)
mp.add_forced_key_binding("F", "solen-fs-upper", toggle_fullscreen)
mp.add_forced_key_binding("t", "solen-pin", toggle_ontop)
mp.add_forced_key_binding("T", "solen-pin-upper", toggle_ontop)
mp.add_forced_key_binding("s", "solen-sub", cycle_sub)
mp.add_forced_key_binding("S", "solen-sub-upper", cycle_sub)
mp.add_forced_key_binding("a", "solen-audio", cycle_audio)
mp.add_forced_key_binding("A", "solen-audio-upper", cycle_audio)
mp.add_forced_key_binding("m", "solen-mute", function()
    local next_m = not state.mute
    mp.set_property_bool("mute", next_m)
    show_toast(next_m and S().mute or S().unmute)
end)
mp.add_forced_key_binding("[", "solen-speed-down", function() step_speed(-1) end)
mp.add_forced_key_binding("]", "solen-speed-up", function() step_speed(1) end)
mp.add_forced_key_binding("ESC", "solen-esc", function()
    if state.fullscreen then
        toggle_fullscreen()
    end
end)

-- ============================================================================
-- 属性监听与来自 Solen 主应用的实时 IPC 脚本消息
-- ============================================================================
mp.observe_property("osd-dimensions", "native", function(_, dim)
    if dim and dim.w and dim.h and dim.w > 0 and dim.h > 0 then
        state.osd_w = dim.w
        state.osd_h = dim.h
        local aspect = dim.w / dim.h
        state.vh = 720
        state.vw = math.max(520, math.floor(720 * aspect + 0.5))
        state.dirty = true
    end
end)

mp.observe_property("pause", "bool", function(_, v)
    state.paused = (v == true)
    state.dirty = true
end)
mp.observe_property("time-pos", "number", function(_, v)
    state.time_pos = v or 0
    if state.ui_alpha > 0.01 then state.dirty = true end
end)
mp.observe_property("duration", "number", function(_, v)
    state.duration = v or 0
    state.dirty = true
end)
mp.observe_property("volume", "number", function(_, v)
    state.volume = v or 100
    state.dirty = true
end)
mp.observe_property("mute", "bool", function(_, v)
    state.mute = (v == true)
    state.dirty = true
end)
mp.observe_property("speed", "number", function(_, v)
    state.speed = v or 1.0
    state.dirty = true
end)
mp.observe_property("ontop", "bool", function(_, v)
    state.ontop = (v == true)
    state.dirty = true
end)
mp.observe_property("focused", "bool", function(_, v)
    if v == false and state.dragging then
        state.dragging = nil
        state.drag_seek_pct = nil
        state.dirty = true
    end
end)
mp.observe_property("fullscreen", "bool", function(_, v)
    state.fullscreen = (v == true)
    state.dirty = true
end)
mp.observe_property("eof-reached", "bool", function(_, v)
    state.eof = (v == true)
    state.dirty = true
end)
mp.observe_property("paused-for-cache", "bool", function(_, v)
    state.buffering = (v == true)
    state.dirty = true
end)
mp.observe_property("media-title", "string", function(_, v)
    state.media_title = v or ""
    state.dirty = true
end)
mp.observe_property("video-params/h", "number", function(_, v)
    state.video_h = v or 0
    state.dirty = true
end)
mp.observe_property("video-format", "string", function(_, v)
    state.video_codec = v or ""
    state.dirty = true
end)
mp.observe_property("track-list", "native", function(_, list)
    local aud, sub = {}, {}
    if type(list) == "table" then
        for _, tr in ipairs(list) do
            if tr.type == "audio" then
                aud[#aud + 1] = tr
            elseif tr.type == "sub" then
                sub[#sub + 1] = tr
            end
        end
    end
    state.audio_tracks = aud
    state.sub_tracks = sub
    state.dirty = true
end)
mp.observe_property("demuxer-cache-state", "native", function(_, st)
    if type(st) == "table" and type(st["seekable-ranges"]) == "table" then
        state.cache_ranges = st["seekable-ranges"]
    else
        state.cache_ranges = {}
    end
    if state.ui_alpha > 0.01 then state.dirty = true end
end)

-- Solen 主应用实时推送的主题、语言、标题与唤醒指令
mp.register_script_message("solen-theme", function(theme_name)
    if THEMES[theme_name] then
        state.theme_name = theme_name
        wake_ui()
        render()
    end
end)

mp.register_script_message("solen-lang", function(lang)
    if STRINGS[lang] then
        state.lang = lang
        state.dirty = true
        render()
    end
end)

mp.register_script_message("solen-title", function(title)
    state.custom_title = title or ""
    wake_ui()
    render()
end)

mp.register_script_message("solen-wake", function()
    wake_ui()
    render()
end)

mp.register_script_message("solen-ontop", function(val)
    state.focus_pulse = false
    local on = (val == "on" or val == "true" or val == "1")
    mp.set_property_bool("ontop", on)
    show_toast(on and S().pinned or S().unpinned)
    wake_ui()
    render()
end)

-- 切流后的待恢复时间点（兼容 mpv 0.35–0.42，避免 loadfile 5 参数签名不兼容）
local pending_resume_at = nil

mp.register_script_message("solen-resume-at", function(sec_str)
    local pos = tonumber(sec_str)
    if pos and pos > 0.5 then
        pending_resume_at = pos
    else
        pending_resume_at = nil
    end
end)

mp.register_script_message("solen-focus", function()
    mp.set_property_bool("window-minimized", false)
    wake_ui()
    render()
    if not state.ontop and not state.focus_pulse then
        state.focus_pulse = true
        mp.set_property_bool("ontop", true)
        mp.add_timeout(0.09, function()
            if state.focus_pulse then
                state.focus_pulse = false
                mp.set_property_bool("ontop", false)
            end
        end)
    end
end)

-- ============================================================================
-- 平滑淡入淡出与定时渲染循环（30Hz，仅在需要更新时重绘）
-- ============================================================================
local IDLE_HIDE_SECS = 1.8
local tick_timer = mp.add_periodic_timer(1 / 30, function()
    local now = mp.get_time()

    -- 静止 1.8s 且鼠标不在控制舱/顶栏且未拖拽时平滑淡出
    if not state.dragging then
        local over_chrome = state.mouse_in_window and is_over_chrome(state.mouse_x, state.mouse_y)
        if not over_chrome and (now - state.last_activity) >= IDLE_HIDE_SECS and not state.paused then
            state.ui_target = 0.0
        end
    end

    -- 指数平滑过渡（淡入快、淡出柔）
    local diff = state.ui_target - state.ui_alpha
    if math.abs(diff) > 0.012 then
        local rate = (diff > 0) and 0.34 or 0.16
        state.ui_alpha = clamp(state.ui_alpha + diff * rate, 0.0, 1.0)
        state.dirty = true
    elseif state.ui_alpha ~= state.ui_target then
        state.ui_alpha = state.ui_target
        state.dirty = true
    end

    -- Toast 淡出期间持续重绘
    if state.toast_text then
        if now >= state.toast_until then
            state.toast_text = nil
            state.dirty = true
        elseif (state.toast_until - now) < 0.30 then
            state.dirty = true
        end
    end

    -- 悬浮控制舱显隐时动态避让内封软字幕，防止控制舱遮挡字幕
    local target_sub_margin = (state.ui_alpha > 0.25) and 144 or 44
    if state.last_sub_margin ~= target_sub_margin then
        state.last_sub_margin = target_sub_margin
        mp.set_property_number("sub-margin-y", target_sub_margin)
    end

    if state.dirty then
        render()
    end
end)

-- 初始立即渲染一帧（确保打开首帧即见 Solen 顶栏与控制舱）；若携带接力时间点则立即精确跳转
mp.register_event("file-loaded", function()
    if pending_resume_at and pending_resume_at > 0.5 then
        local target = pending_resume_at
        pending_resume_at = nil
        mp.commandv("seek", tostring(target), "absolute", "exact")
    end
    wake_ui()
    render()
end)

render()
msg.verbose("Solen custom OSC initialized (theme=" .. state.theme_name .. ")")
