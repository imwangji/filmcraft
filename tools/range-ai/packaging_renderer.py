"""Parametric Motion-Graphics Packaging Renderer for FilmCraft MAJI TV (`MAJI-54`).

Renders broadcast-grade H.264 MP4 motion-graphics clips (`yuv420p`, `-bf 0`,
`-g 15`, `+faststart`) for the 6 Xiaolin-style packaging templates produced by
`packaging_blueprint.py`, using Pillow + NumPy piped directly into `ffmpeg`.

Supports:
  - `side_card`        (640x720 floating editorial info / concept card)
  - `kinetic_callout`  (1160x220 floating top kinetic highlighter strip)
  - `data_metric`      (1920x1080 rolling big-number impact card + dashed box)
  - `dual_compare`     (1920x1080 side-by-side light/dark contrast card)
  - `quote_card`       (1920x1080 authority quote card with line-by-line reveal)
  - `timeline_chart`   (1920x1080 animated coordinate/timeline with node bubbles)
"""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import math
import os
from pathlib import Path
import subprocess
from typing import Any

import numpy as np
from PIL import Image, ImageDraw, ImageFont

import packaging_blueprint
import proxies
import rough_cut


_FONT_CACHE: dict[tuple[str, int], ImageFont.FreeTypeFont | ImageFont.ImageFont] = {}

_BOLD_FONT_CANDIDATES = (
    r"C:\Windows\Fonts\msyhbd.ttc",
    r"C:\Windows\Fonts\Dengb.ttf",
    r"C:\Windows\Fonts\simhei.ttf",
    r"C:\Windows\Fonts\NotoSansSC-VF.ttf",
    "/usr/share/fonts/opentype/noto/NotoSansCJK-Bold.ttc",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf",
)

_REGULAR_FONT_CANDIDATES = (
    r"C:\Windows\Fonts\msyh.ttc",
    r"C:\Windows\Fonts\Deng.ttf",
    r"C:\Windows\Fonts\NotoSansSC-VF.ttf",
    r"C:\Windows\Fonts\msyhbd.ttc",
    "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
)


def _load_font(size: int, bold: bool = False) -> ImageFont.FreeTypeFont | ImageFont.ImageFont:
    key = ("bold" if bold else "reg", max(10, int(size)))
    cached = _FONT_CACHE.get(key)
    if cached is not None:
        return cached
    candidates = _BOLD_FONT_CANDIDATES if bold else _REGULAR_FONT_CANDIDATES
    for path in candidates:
        if os.path.isfile(path):
            try:
                font = ImageFont.truetype(path, key[1])
                _FONT_CACHE[key] = font
                return font
            except OSError:
                continue
    font = ImageFont.load_default()
    _FONT_CACHE[key] = font
    return font


def _hex_rgb(hex_color: str) -> tuple[int, int, int]:
    h = (hex_color or "#FFFFFF").strip().lstrip("#")
    if len(h) == 3:
        h = "".join(c * 2 for c in h)
    if len(h) != 6:
        return (255, 255, 255)
    return (int(h[0:2], 16), int(h[2:4], 16), int(h[4:6], 16))


def _hex_rgba(hex_color: str, alpha: int = 255) -> tuple[int, int, int, int]:
    r, g, b = _hex_rgb(hex_color)
    return (r, g, b, max(0, min(255, int(alpha))))


def _blend_rgb(c1: tuple[int, int, int], c2: tuple[int, int, int], t: float) -> tuple[int, int, int]:
    t = max(0.0, min(1.0, float(t)))
    return (
        int(round(c1[0] + (c2[0] - c1[0]) * t)),
        int(round(c1[1] + (c2[1] - c1[1]) * t)),
        int(round(c1[2] + (c2[2] - c1[2]) * t)),
    )


def _clamp01(x: float) -> float:
    return 0.0 if x <= 0.0 else (1.0 if x >= 1.0 else x)


def _ease_out_cubic(t: float) -> float:
    t = _clamp01(t)
    return 1.0 - (1.0 - t) ** 3


def _ease_out_expo(t: float) -> float:
    t = _clamp01(t)
    return 1.0 if t >= 1.0 else 1.0 - (2.0 ** (-10.0 * t))


def _ease_out_back(t: float) -> float:
    t = _clamp01(t)
    c1 = 1.45
    c3 = c1 + 1.0
    return 1.0 + c3 * ((t - 1.0) ** 3) + c1 * ((t - 1.0) ** 2)


def _prog(t_sec: float, start_s: float, dur_s: float) -> float:
    if dur_s <= 0.0:
        return 1.0 if t_sec >= start_s else 0.0
    return _clamp01((t_sec - start_s) / dur_s)


def _accent_for_role(style: dict[str, Any], role: str | None) -> str:
    r = (role or "gold").lower()
    if r == "alert":
        return str(style["accent_red"])
    if r == "positive":
        return str(style["accent_green"])
    if r == "cyan":
        return str(style["accent_cyan"])
    return str(style["accent_gold"])


def _measure_text(draw: ImageDraw.ImageDraw, text: str, font: Any) -> tuple[int, int]:
    bbox = draw.textbbox((0, 0), text, font=font)
    return (max(0, int(bbox[2] - bbox[0])), max(0, int(bbox[3] - bbox[1])))


def _wrap_text(
    draw: ImageDraw.ImageDraw,
    text: str,
    font: Any,
    max_width: int,
    max_lines: int = 3,
) -> list[str]:
    clean = (text or "").strip()
    if not clean:
        return []
    lines: list[str] = []
    cur = ""
    for ch in clean:
        if ch == "\n":
            if cur:
                lines.append(cur)
                cur = ""
            continue
        trial = cur + ch
        w, _ = _measure_text(draw, trial, font)
        if w <= max_width or not cur:
            cur = trial
        else:
            lines.append(cur)
            cur = ch
            if len(lines) >= max_lines:
                break
    if cur and len(lines) < max_lines:
        lines.append(cur)
    if len(lines) == max_lines:
        # Ensure last line fits nicely
        last = lines[-1]
        while len(last) > 2 and _measure_text(draw, last, font)[0] > max_width:
            last = last[:-2] + "…"
        lines[-1] = last
    return lines


def _draw_dashed_rounded_rect(
    draw: ImageDraw.ImageDraw,
    box: tuple[int, int, int, int],
    color: tuple[int, int, int, int],
    width: int = 5,
    dash: int = 18,
    gap: int = 12,
    progress: float = 1.0,
) -> None:
    x0, y0, x1, y1 = box
    w_len = max(1, x1 - x0)
    h_len = max(1, y1 - y0)
    perimeter = 2 * (w_len + h_len)
    limit = perimeter * _clamp01(progress)
    edges = [
        ((x0, y0), (x1, y0), w_len),
        ((x1, y0), (x1, y1), h_len),
        ((x1, y1), (x0, y1), w_len),
        ((x0, y1), (x0, y0), h_len),
    ]
    traveled = 0.0
    step = float(dash + gap)
    for (ax, ay), (bx, by), elen in edges:
        if traveled >= limit:
            break
        dx = (bx - ax) / float(elen)
        dy = (by - ay) / float(elen)
        pos = 0.0
        while pos < elen and traveled + pos < limit:
            seg_end = min(float(elen), pos + dash, max(0.0, limit - traveled))
            if seg_end > pos + 1.0:
                p0 = (int(round(ax + dx * pos)), int(round(ay + dy * pos)))
                p1 = (int(round(ax + dx * seg_end)), int(round(ay + dy * seg_end)))
                draw.line([p0, p1], fill=color, width=width)
            pos += step
        traveled += elen


def _make_editorial_backdrop(w: int, h: int, style: dict[str, Any], accent_hex: str) -> Image.Image:
    """Create a rich, static editorial backdrop with subtle radial glow & architectural dot grid."""
    bg1 = np.array(_hex_rgb(style["bg_primary"]), dtype=np.float32)
    bg2 = np.array(_hex_rgb(style["bg_secondary"]), dtype=np.float32)
    acc = np.array(_hex_rgb(accent_hex), dtype=np.float32)

    yy = np.linspace(0.0, 1.0, h, dtype=np.float32)[:, None]
    xx = np.linspace(0.0, 1.0, w, dtype=np.float32)[None, :]
    grad = np.clip((xx * 0.45 + yy * 0.55), 0.0, 1.0)[:, :, None]
    canvas = bg1[None, None, :] * (1.0 - grad) + bg2[None, None, :] * grad

    # Soft ambient corner glow (top-right)
    dist2 = ((xx - 0.85) ** 2) * 1.4 + ((yy - 0.14) ** 2)
    glow = np.exp(-dist2 * 5.2)[:, :, None] * 0.14
    canvas = np.clip(canvas * (1.0 - glow) + acc[None, None, :] * glow, 0, 255)

    img = Image.fromarray(canvas.astype(np.uint8), mode="RGB")
    draw = ImageDraw.Draw(img, "RGBA")
    grid_rgba = _hex_rgba(style["grid_color"], 155)
    step = 44 if w >= 1200 else 32
    for gx in range(step // 2, w, step):
        for gy in range(step // 2, h, step):
            draw.ellipse((gx - 1, gy - 1, gx + 1, gy + 1), fill=grid_rgba)
    return img


def _draw_pill(
    draw: ImageDraw.ImageDraw,
    x: int,
    y: int,
    text: str,
    bg_rgba: tuple[int, int, int, int],
    fg_rgba: tuple[int, int, int, int],
    font: Any,
    pad_x: int = 18,
    pad_y: int = 8,
) -> tuple[int, int]:
    # Draw pill with exact centered text bbox
    tb = draw.textbbox((0, 0), text, font=font)
    tw = max(0, int(tb[2] - tb[0]))
    th = max(0, int(tb[3] - tb[1]))
    pw = tw + pad_x * 2
    ph = th + pad_y * 2
    draw.rounded_rectangle((x, y, x + pw, y + ph), radius=ph // 2, fill=bg_rgba)
    draw.text((x + pad_x - tb[0], y + pad_y - tb[1]), text, font=font, fill=fg_rgba)
    return (pw, ph)


def _render_side_card_frame(
    base: Image.Image,
    payload: dict[str, Any],
    style: dict[str, Any],
    t: float,
    dur: float,
) -> Image.Image:
    w, h = base.size  # 640x720
    frame = base.copy()
    draw = ImageDraw.Draw(frame, "RGBA")
    accent_hex = _accent_for_role(style, payload.get("accent_role"))
    accent = _hex_rgb(accent_hex)
    card_bg = _hex_rgba(style["card_bg"], 248)
    border = _hex_rgba(style["card_border"], 255)
    txt_pri = _hex_rgb(style["text_primary"])
    txt_sec = _hex_rgb(style["text_secondary"])

    # Outer editorial card frame
    margin = 16
    draw.rounded_rectangle(
        (margin, margin, w - margin, h - margin),
        radius=26,
        fill=card_bg,
        outline=border,
        width=3,
    )

    # Top animated accent stripe
    bar_p = _ease_out_cubic(_prog(t, 0.06, 0.45))
    bar_w = int((w - margin * 2 - 48) * bar_p)
    if bar_w > 6:
        draw.rounded_rectangle(
            (margin + 24, margin + 20, margin + 24 + bar_w, margin + 29),
            radius=5,
            fill=(*accent, 255),
        )

    # Category pill badge
    pill_p = _ease_out_cubic(_prog(t, 0.10, 0.30))
    f_badge = _load_font(22, bold=True)
    badge = str(payload.get("badge") or "核心概念")
    _draw_pill(
        draw,
        margin + 28,
        margin + 48,
        badge,
        (*accent, int(45 * pill_p)),
        (*accent, int(255 * pill_p)),
        f_badge,
        pad_x=16,
        pad_y=7,
    )

    # Bold wrapped title
    title_p = _ease_out_cubic(_prog(t, 0.16, 0.35))
    title_dy = int((1.0 - title_p) * 18)
    f_title = _load_font(40, bold=True)
    title_lines = _wrap_text(draw, str(payload.get("title") or "核心要点"), f_title, w - 92, max_lines=2)
    ty = margin + 106 + title_dy
    for ln in title_lines:
        draw.text((margin + 28, ty), ln, font=f_title, fill=(*txt_pri, int(255 * title_p)))
        ty += 52

    # Divider hairline
    div_y = ty + 12
    div_p = _ease_out_cubic(_prog(t, 0.28, 0.35))
    draw.line(
        [(margin + 28, div_y), (margin + 28 + int((w - 92) * div_p), div_y)],
        fill=_hex_rgba(style["card_border"], 220),
        width=2,
    )

    # Sequential numbered bullet cards
    bullets = list(payload.get("bullets") or [])[:3]
    f_num = _load_font(22, bold=True)
    f_bul = _load_font(27, bold=False)
    by = div_y + 26
    for idx, btxt in enumerate(bullets):
        bp = _ease_out_cubic(_prog(t, 0.36 + idx * 0.40, 0.38))
        if bp <= 0.01:
            continue
        dx = int((1.0 - bp) * 32)
        lines = _wrap_text(draw, str(btxt), f_bul, w - 166, max_lines=2)
        card_h = max(84, 32 + len(lines) * 38)
        bx0 = margin + 28 + dx
        bx1 = w - margin - 28
        fill_bul = _hex_rgba(style["bg_secondary"], int(215 * bp))
        draw.rounded_rectangle((bx0, by, bx1, by + card_h), radius=16, fill=fill_bul)
        draw.rounded_rectangle((bx0, by + 12, bx0 + 6, by + card_h - 12), radius=3, fill=(*accent, int(255 * bp)))
        draw.text((bx0 + 22, by + 18), f"{idx + 1:02d}", font=f_num, fill=(*accent, int(255 * bp)))
        ly = by + 16
        for ln in lines:
            draw.text((bx0 + 66, ly), ln, font=f_bul, fill=(*txt_pri, int(255 * bp)))
            ly += 36
        by += card_h + 18

    # Footer tag
    foot_p = _ease_out_cubic(_prog(t, 0.45, 0.35))
    f_foot = _load_font(20, bold=False)
    footer = str(payload.get("footer_tag") or "MAJI TV · 包装资料卡")
    draw.text((margin + 28, h - margin - 46), f"●  {footer}", font=f_foot, fill=(*txt_sec, int(220 * foot_p)))

    # Subtle bottom progress bar showing card duration
    prog_w = int((w - margin * 2 - 56) * _clamp01(t / max(0.1, dur)))
    draw.rounded_rectangle(
        (margin + 28, h - margin - 14, margin + 28 + prog_w, h - margin - 10),
        radius=2,
        fill=(*accent, 180),
    )
    return frame


def _render_kinetic_callout_frame(
    base: Image.Image,
    payload: dict[str, Any],
    style: dict[str, Any],
    t: float,
    dur: float,
) -> Image.Image:
    w, h = base.size  # 1160x220
    frame = base.copy()
    draw = ImageDraw.Draw(frame, "RGBA")
    accent_hex = _accent_for_role(style, payload.get("accent_role"))
    accent = _hex_rgb(accent_hex)
    hl_bg = _hex_rgb(style["highlighter"])
    hl_fg = _hex_rgb(style["highlighter_text"])
    txt_pri = _hex_rgb(style["text_primary"])

    # Clean floating capsule bar
    draw.rounded_rectangle(
        (10, 10, w - 10, h - 10),
        radius=22,
        fill=_hex_rgba(style["card_bg"], 248),
        outline=_hex_rgba(style["card_border"], 255),
        width=3,
    )
    # Left glowing vertical pillar
    pil_p = _ease_out_cubic(_prog(t, 0.04, 0.28))
    bar_h = int((h - 52) * pil_p)
    draw.rounded_rectangle((28, 26, 38, 26 + max(8, bar_h)), radius=5, fill=(*accent, 255))

    # Kicker pill
    f_kick = _load_font(21, bold=True)
    kicker = str(payload.get("kicker") or "KEY POINT")
    kp = _ease_out_cubic(_prog(t, 0.06, 0.25))
    _draw_pill(
        draw,
        58,
        28,
        kicker,
        (*accent, int(45 * kp)),
        (*accent, int(255 * kp)),
        f_kick,
        pad_x=14,
        pad_y=5,
    )

    # Headline with animated fluorescent highlighter sweep behind highlight_word
    headline = str(payload.get("headline") or "核心结论")
    hw = str(payload.get("highlight_word") or "").strip()
    f_head = _load_font(50, bold=True)
    # Shrink slightly if very wide
    if _measure_text(draw, headline, f_head)[0] > w - 120:
        f_head = _load_font(40, bold=True)
    hp = _ease_out_cubic(_prog(t, 0.10, 0.30))
    hx = 58
    hy = 92 + int((1.0 - hp) * 16)

    hl_p = _ease_out_cubic(_prog(t, 0.42, 0.45))
    idx = headline.find(hw) if (hw and len(hw) >= 1) else -1
    if idx >= 0 and hl_p > 0.02:
        pre = headline[:idx]
        mid = headline[idx : idx + len(hw)]
        post = headline[idx + len(hw) :]
        pre_w = int(draw.textlength(pre, font=f_head)) if pre else 0
        mid_w = int(draw.textlength(mid, font=f_head))
        tb = draw.textbbox((hx + pre_w, hy), mid, font=f_head)
        pad_x, pad_y = 6, 8
        rx0 = tb[0] - pad_x
        ry0 = tb[1] - pad_y
        rx1_full = tb[2] + pad_x
        ry1 = tb[3] + pad_y
        sweep_w = max(8, int((rx1_full - rx0) * hl_p))
        draw.rounded_rectangle(
            (rx0, ry0, rx0 + sweep_w, ry1),
            radius=10,
            fill=(*hl_bg, int(245 * hp)),
        )
        if pre:
            draw.text((hx, hy), pre, font=f_head, fill=(*txt_pri, int(255 * hp)))
        mid_col = _blend_rgb(txt_pri, hl_fg, hl_p)
        draw.text((hx + pre_w, hy), mid, font=f_head, fill=(*mid_col, int(255 * hp)))
        if post:
            draw.text((hx + pre_w + mid_w, hy), post, font=f_head, fill=(*txt_pri, int(255 * hp)))
    else:
        draw.text((hx, hy), headline, font=f_head, fill=(*txt_pri, int(255 * hp)))

    # Bottom thin timing indicator
    tw = int((w - 116) * _clamp01(t / max(0.1, dur)))
    draw.rounded_rectangle((58, h - 22, 58 + tw, h - 18), radius=2, fill=(*accent, 210))
    return frame


def _render_data_metric_frame(
    base: Image.Image,
    payload: dict[str, Any],
    style: dict[str, Any],
    t: float,
    dur: float,
) -> Image.Image:
    w, h = base.size  # 1920x1080
    frame = base.copy()
    draw = ImageDraw.Draw(frame, "RGBA")
    accent_hex = _accent_for_role(style, payload.get("accent_role"))
    accent = _hex_rgb(accent_hex)
    txt_pri = _hex_rgb(style["text_primary"])
    txt_sec = _hex_rgb(style["text_secondary"])

    # Center editorial showcase card
    cx0, cy0, cx1, cy1 = 180, 120, w - 180, h - 120
    card_p = _ease_out_cubic(_prog(t, 0.0, 0.35))
    dy = int((1.0 - card_p) * 32)
    draw.rounded_rectangle(
        (cx0, cy0 + dy, cx1, cy1 + dy),
        radius=34,
        fill=_hex_rgba(style["card_bg"], int(245 * card_p)),
        outline=_hex_rgba(style["card_border"], int(255 * card_p)),
        width=3,
    )

    # Top badge
    f_badge = _load_font(28, bold=True)
    badge = str(payload.get("badge") or "核心数据")
    _draw_pill(draw, cx0 + 64, cy0 + 54 + dy, badge, (*accent, 50), (*accent, 255), f_badge, pad_x=22, pad_y=10)

    # Headline above or beside number
    f_head = _load_font(48, bold=True)
    headline = str(payload.get("headline") or "关键量化指标")
    hp = _ease_out_cubic(_prog(t, 0.14, 0.35))
    draw.text((cx0 + 64, cy0 + 132 + dy), headline, font=f_head, fill=(*txt_pri, int(255 * hp)))

    # Rolling number counter!
    target = float(payload.get("target_value") or 0.0)
    decimals = int(payload.get("decimals") or 0)
    prefix = str(payload.get("prefix") or "")
    unit = str(payload.get("unit") or "")
    roll_p = _ease_out_expo(_prog(t, 0.12, 1.15))
    cur_val = target * roll_p
    if decimals > 0:
        num_str = f"{prefix}{cur_val:.{decimals}f}{unit}"
    else:
        num_str = f"{prefix}{int(round(cur_val))}{unit}"

    f_num = _load_font(172 if len(num_str) <= 7 else 132, bold=True)
    # Center rolling metric number accurately using true textbbox
    tb = draw.textbbox((0, 0), num_str, font=f_num)
    nw = max(0, int(tb[2] - tb[0]))
    nh = max(0, int(tb[3] - tb[1]))
    nx = (w - nw) // 2 - tb[0]
    ny = (h - nh) // 2 - 20 + dy - tb[1]
    vis_x0, vis_y0, vis_x1, vis_y1 = nx + tb[0], ny + tb[1], nx + tb[2], ny + tb[3]

    # Xiaolin signature animated dashed highlight box around the rolling metric!
    box_pad_x, box_pad_y = 66, 36
    hbox = (vis_x0 - box_pad_x, vis_y0 - box_pad_y, vis_x1 + box_pad_x, vis_y1 + box_pad_y)
    box_p = _ease_out_cubic(_prog(t, 0.35, 0.65))
    draw.rounded_rectangle(hbox, radius=24, fill=(*accent, int(26 * box_p)))
    _draw_dashed_rounded_rect(draw, hbox, (*accent, 245), width=5, dash=22, gap=14, progress=box_p)

    # Draw rolling metric number
    draw.text((nx, ny), num_str, font=f_num, fill=(*accent, int(255 * min(1.0, card_p + 0.15))))

    # Animated benchmark bar below metric
    bar_y = hbox[3] + 54
    bar_x0, bar_x1 = cx0 + 90, cx1 - 90
    bar_fill_p = _ease_out_cubic(_prog(t, 0.45, 0.85))
    draw.rounded_rectangle((bar_x0, bar_y, bar_x1, bar_y + 18), radius=9, fill=_hex_rgba(style["bg_secondary"], 255))
    fill_end = bar_x0 + int((bar_x1 - bar_x0) * 0.78 * bar_fill_p)
    if fill_end > bar_x0 + 10:
        draw.rounded_rectangle((bar_x0, bar_y, fill_end, bar_y + 18), radius=9, fill=(*accent, 255))

    # Context line
    f_ctx = _load_font(34, bold=False)
    ctx_txt = str(payload.get("context") or "")
    cp = _ease_out_cubic(_prog(t, 0.55, 0.40))
    ctx_lines = _wrap_text(draw, ctx_txt, f_ctx, (cx1 - cx0) - 180, max_lines=2)
    cy = bar_y + 40
    for ln in ctx_lines:
        lw, _ = _measure_text(draw, ln, f_ctx)
        draw.text(((w - lw) // 2, cy), ln, font=f_ctx, fill=(*txt_sec, int(245 * cp)))
        cy += 46
    return frame


def _render_dual_compare_frame(
    base: Image.Image,
    payload: dict[str, Any],
    style: dict[str, Any],
    t: float,
    dur: float,
) -> Image.Image:
    w, h = base.size  # 1920x1080
    frame = base.copy()
    draw = ImageDraw.Draw(frame, "RGBA")
    accent_hex = _accent_for_role(style, payload.get("accent_role"))
    accent = _hex_rgb(accent_hex)
    cyan = _hex_rgb(style["accent_cyan"])
    txt_pri = _hex_rgb(style["text_primary"])
    txt_sec = _hex_rgb(style["text_secondary"])
    txt_dark = _hex_rgb(style["text_dark"])
    txt_dark_m = _hex_rgb(style["text_dark_muted"])

    # Header
    hp = _ease_out_cubic(_prog(t, 0.0, 0.30))
    f_badge = _load_font(26, bold=True)
    f_title = _load_font(52, bold=True)
    _draw_pill(draw, 110, 68, str(payload.get("badge") or "关键对比"), (*accent, 50), (*accent, 255), f_badge, 20, 8)
    draw.text((290, 66), str(payload.get("title") or "核心反差对照"), font=f_title, fill=(*txt_pri, int(255 * hp)))

    # Left card (cool muted dark editorial panel)
    lp = _ease_out_cubic(_prog(t, 0.12, 0.42))
    l_dx = int((1.0 - lp) * -60)
    lx0, ly0, lx1, ly1 = 110 + l_dx, 180, 910 + l_dx, 880
    draw.rounded_rectangle(
        (lx0, ly0, lx1, ly1),
        radius=28,
        fill=_hex_rgba(style["card_bg"], int(242 * lp)),
        outline=_hex_rgba(style["card_border"], int(255 * lp)),
        width=3,
    )
    f_col_h = _load_font(38, bold=True)
    f_pt = _load_font(33, bold=False)
    draw.rounded_rectangle((lx0 + 36, ly0 + 34, lx0 + 210, ly0 + 44), radius=5, fill=(*cyan, int(230 * lp)))
    draw.text((lx0 + 36, ly0 + 62), str(payload.get("left_label") or "传统认知 / 现状"), font=f_col_h, fill=(*txt_pri, int(255 * lp)))
    py = ly0 + 148
    for idx, pt in enumerate((payload.get("left_points") or [])[:3]):
        pp = _ease_out_cubic(_prog(t, 0.28 + idx * 0.28, 0.32))
        if pp <= 0.01:
            continue
        lines = _wrap_text(draw, str(pt), f_pt, 680, max_lines=2)
        bh = max(92, 34 + len(lines) * 44)
        draw.rounded_rectangle((lx0 + 36, py, lx1 - 36, py + bh), radius=16, fill=_hex_rgba(style["bg_secondary"], int(225 * pp)))
        draw.text((lx0 + 60, py + 24), f"0{idx + 1}", font=_load_font(26, bold=True), fill=(*cyan, int(255 * pp)))
        ty = py + 22
        for ln in lines:
            draw.text((lx0 + 118, ty), ln, font=f_pt, fill=(*txt_sec, int(255 * pp)))
            ty += 44
        py += bh + 22

    # Right card (high-contrast crisp light editorial panel — Xiaolin C04 contrast coding!)
    rp = _ease_out_cubic(_prog(t, 0.62, 0.42))
    if rp > 0.01:
        r_dx = int((1.0 - rp) * 60)
        rx0, ry0, rx1, ry1 = 1010 + r_dx, 180, 1810 + r_dx, 880
        draw.rounded_rectangle(
            (rx0, ry0, rx1, ry1),
            radius=28,
            fill=_hex_rgba(style["card_light_bg"], int(252 * rp)),
            outline=(*accent, int(255 * rp)),
            width=5,
        )
        draw.rounded_rectangle((rx0 + 36, ry0 + 34, rx0 + 240, ry0 + 44), radius=5, fill=(*accent, int(255 * rp)))
        draw.text((rx0 + 36, ry0 + 62), str(payload.get("right_label") or "核心转折 / 真相"), font=f_col_h, fill=(*txt_dark, int(255 * rp)))
        py = ry0 + 148
        for idx, pt in enumerate((payload.get("right_points") or [])[:3]):
            pp = _ease_out_cubic(_prog(t, 0.85 + idx * 0.30, 0.34))
            if pp <= 0.01:
                continue
            lines = _wrap_text(draw, str(pt), f_pt, 680, max_lines=2)
            bh = max(92, 34 + len(lines) * 44)
            draw.rounded_rectangle((rx0 + 36, py, rx1 - 36, py + bh), radius=16, fill=(*accent, int(30 * pp)))
            draw.text((rx0 + 60, py + 24), f"0{idx + 1}", font=_load_font(26, bold=True), fill=(*accent, int(255 * pp)))
            ty = py + 22
            for ln in lines:
                draw.text((rx0 + 118, ty), ln, font=f_pt, fill=(*txt_dark, int(255 * pp)))
                ty += 44
            py += bh + 22

    # Center VS badge with back-overshoot pop
    vsp = _ease_out_back(_prog(t, 0.55, 0.35))
    if vsp > 0.02:
        rad = max(8, int(52 * vsp))
        cx, cy = w // 2, 530
        draw.ellipse((cx - rad, cy - rad, cx + rad, cy + rad), fill=(*accent, 255), outline=_hex_rgba(style["bg_primary"], 255), width=6)
        f_vs = _load_font(max(14, int(36 * vsp)), bold=True)
        vw, vh = _measure_text(draw, "VS", f_vs)
        draw.text((cx - vw // 2, cy - vh // 2 - 4), "VS", font=f_vs, fill=_hex_rgba(style["highlighter_text"], 255))

    # Bottom verdict ribbon
    vp = _ease_out_cubic(_prog(t, 1.35, 0.38))
    verdict = str(payload.get("verdict") or "")
    if vp > 0.01 and verdict:
        f_v = _load_font(32, bold=True)
        vw, _ = _measure_text(draw, f"结论 · {verdict}", f_v)
        px0 = max(110, (w - vw) // 2 - 40)
        px1 = min(w - 110, (w + vw) // 2 + 40)
        draw.rounded_rectangle((px0, 926, px1, 998), radius=18, fill=(*accent, int(44 * vp)), outline=(*accent, int(210 * vp)), width=2)
        draw.text(((w - vw) // 2, 942), f"结论 · {verdict}", font=f_v, fill=(*txt_pri, int(255 * vp)))
    _ = txt_dark_m
    return frame


def _render_quote_card_frame(
    base: Image.Image,
    payload: dict[str, Any],
    style: dict[str, Any],
    t: float,
    dur: float,
) -> Image.Image:
    w, h = base.size  # 1920x1080
    frame = base.copy()
    draw = ImageDraw.Draw(frame, "RGBA")
    accent_hex = _accent_for_role(style, payload.get("accent_role"))
    accent = _hex_rgb(accent_hex)
    txt_pri = _hex_rgb(style["text_primary"])
    txt_sec = _hex_rgb(style["text_secondary"])

    # Main editorial quote stage
    cx0, cy0, cx1, cy1 = 160, 140, w - 160, h - 140
    cp = _ease_out_cubic(_prog(t, 0.0, 0.32))
    draw.rounded_rectangle(
        (cx0, cy0, cx1, cy1),
        radius=32,
        fill=_hex_rgba(style["card_bg"], int(242 * cp)),
        outline=_hex_rgba(style["card_border"], int(255 * cp)),
        width=3,
    )

    # Left vertical glowing bar
    bp = _ease_out_cubic(_prog(t, 0.08, 0.42))
    draw.rounded_rectangle((cx0 + 58, cy0 + 70, cx0 + 70, cy0 + 70 + int(620 * bp)), radius=6, fill=(*accent, 255))

    # Oversized translucent quotation mark top-right (signature Xiaolin C03 motif!)
    f_qmark = _load_font(260, bold=True)
    draw.text((cx1 - 240, cy0 + 18), "“", font=f_qmark, fill=(*accent, int(55 * cp)))

    # Speaker badge & role
    sp = _ease_out_cubic(_prog(t, 0.12, 0.32))
    f_spk = _load_font(38, bold=True)
    f_role = _load_font(26, bold=False)
    speaker = str(payload.get("speaker_name") or "权威观点")
    role = str(payload.get("speaker_role") or "核心人物")
    pw, ph = _draw_pill(draw, cx0 + 110, cy0 + 76, speaker, (*accent, int(235 * sp)), _hex_rgba(style["highlighter_text"], int(255 * sp)), f_spk, 24, 10)
    draw.text((cx0 + 110 + pw + 24, cy0 + 92), role, font=f_role, fill=(*txt_sec, int(245 * sp)))

    # Progressive line-by-line large white quote lines (C03 style!)
    lines = list(payload.get("quote_lines") or [])[:3]
    f_line = _load_font(62 if len(lines) <= 2 else 54, bold=True)
    qy = cy0 + 230
    for idx, ln in enumerate(lines):
        lp = _ease_out_cubic(_prog(t, 0.25 + idx * 0.55, 0.42))
        if lp <= 0.01:
            continue
        dy = int((1.0 - lp) * 28)
        wrapped = _wrap_text(draw, str(ln), f_line, (cx1 - cx0) - 240, max_lines=2)
        for wl in wrapped:
            draw.text((cx0 + 110, qy + dy), wl, font=f_line, fill=(*txt_pri, int(255 * lp)))
            qy += 86
        qy += 18

    # Source attribution footer
    fp = _ease_out_cubic(_prog(t, 0.80, 0.40))
    f_src = _load_font(26, bold=False)
    src_tag = str(payload.get("source_tag") or "权威原话 · 重点摘录")
    draw.text((cx0 + 110, cy1 - 88), f"—  {src_tag}", font=f_src, fill=(*txt_sec, int(225 * fp)))
    return frame


def _render_timeline_chart_frame(
    base: Image.Image,
    payload: dict[str, Any],
    style: dict[str, Any],
    t: float,
    dur: float,
) -> Image.Image:
    w, h = base.size  # 1920x1080
    frame = base.copy()
    draw = ImageDraw.Draw(frame, "RGBA")
    accent_hex = _accent_for_role(style, payload.get("accent_role"))
    accent = _hex_rgb(accent_hex)
    cyan = _hex_rgb(style["accent_cyan"])
    txt_pri = _hex_rgb(style["text_primary"])
    txt_sec = _hex_rgb(style["text_secondary"])

    # Framed chart stage
    cx0, cy0, cx1, cy1 = 120, 100, w - 120, h - 100
    draw.rounded_rectangle(
        (cx0, cy0, cx1, cy1),
        radius=30,
        fill=_hex_rgba(style["card_bg"], 244),
        outline=_hex_rgba(style["card_border"], 255),
        width=3,
    )

    # Header
    f_badge = _load_font(26, bold=True)
    f_title = _load_font(48, bold=True)
    _draw_pill(draw, cx0 + 52, cy0 + 42, str(payload.get("badge") or "演进时间轴"), (*cyan, 50), (*cyan, 255), f_badge, 20, 8)
    draw.text((cx0 + 250, cy0 + 40), str(payload.get("title") or "关键演进脉络"), font=f_title, fill=(*txt_pri, 255))

    # Chart inner plot area
    px0, py0, px1, py1 = cx0 + 96, cy0 + 190, cx1 - 96, cy1 - 165
    # Horizontal subtle guide lines
    for gi in range(5):
        gy = int(py0 + (py1 - py0) * (gi / 4.0))
        draw.line([(px0, gy), (px1, gy)], fill=_hex_rgba(style["card_border"], 120), width=2)

    nodes = list(payload.get("nodes") or [])[:4]
    if len(nodes) < 2:
        nodes = [
            {"label": "阶段 01", "caption": "起点观察", "value": 0.30},
            {"label": "阶段 02", "caption": "关键转折", "value": 0.62},
            {"label": "阶段 03", "caption": "跃迁结果", "value": 0.90},
        ]
    n = len(nodes)
    pts: list[tuple[int, int]] = []
    for idx, nd in enumerate(nodes):
        frac = idx / float(max(1, n - 1))
        nx = int(px0 + 90 + (px1 - px0 - 180) * frac)
        val = max(0.18, min(0.92, float(nd.get("value") or (0.3 + 0.55 * frac))))
        ny = int(py1 - (py1 - py0 - 70) * val)
        pts.append((nx, ny))

    # Animate polyline left-to-right (C05 style)
    line_p = _ease_out_cubic(_prog(t, 0.22, min(1.9, max(1.0, dur * 0.52))))
    total_segs = max(1, n - 1)
    prog_segs = line_p * total_segs

    for si in range(total_segs):
        seg_p = _clamp01(prog_segs - si)
        if seg_p <= 0.0:
            continue
        ax, ay = pts[si]
        bx, by = pts[si + 1]
        ex = int(round(ax + (bx - ax) * seg_p))
        ey = int(round(ay + (by - ay) * seg_p))
        # Subtle glow under curve
        draw.line([(ax, ay), (ex, ey)], fill=(*cyan, 90), width=14)
        draw.line([(ax, ay), (ex, ey)], fill=(*cyan, 255), width=6)

    # Sequential glowing node dots + elevated callout cards
    f_lbl = _load_font(28, bold=True)
    f_cap = _load_font(26, bold=False)
    for idx, nd in enumerate(nodes):
        appear_t = 0.22 + (idx / float(max(1, n - 1))) * min(1.85, max(0.95, dur * 0.50))
        np_val = _ease_out_back(_prog(t, appear_t, 0.36))
        if np_val <= 0.02:
            continue
        nx, ny = pts[idx]
        is_last = idx == n - 1
        dot_col = accent if is_last else cyan

        # Vertical drop line to x-axis
        draw.line([(nx, ny + 18), (nx, py1)], fill=(*dot_col, int(90 * min(1.0, np_val))), width=2)

        # Glowing outer halo + crisp node circle
        r_out = max(6, int(22 * min(1.15, np_val)))
        r_in = max(4, int(11 * min(1.15, np_val)))
        draw.ellipse((nx - r_out, ny - r_out, nx + r_out, ny + r_out), fill=(*dot_col, 70))
        draw.ellipse((nx - r_in, ny - r_in, nx + r_in, ny + r_in), fill=(*dot_col, 255), outline=(255, 255, 255, 255), width=3)

        # Label on x-axis
        lbl = str(nd.get("label") or f"阶段 {idx + 1}")
        lw, _ = _measure_text(draw, lbl, f_lbl)
        draw.text((nx - lw // 2, py1 + 22), lbl, font=f_lbl, fill=(*dot_col, int(255 * min(1.0, np_val))))

        # Floating callout card above node
        cap = str(nd.get("caption") or "")
        cap_lines = _wrap_text(draw, cap, f_cap, 260, max_lines=2)
        bw = 292
        bh = max(78, 28 + len(cap_lines) * 34)
        bx0 = max(cx0 + 36, min(cx1 - 36 - bw, nx - bw // 2))
        by0 = max(cy0 + 132, ny - bh - 34)
        alpha_c = int(245 * min(1.0, np_val))
        draw.rounded_rectangle(
            (bx0, by0, bx0 + bw, by0 + bh),
            radius=16,
            fill=_hex_rgba(style["bg_secondary"], alpha_c),
            outline=(*dot_col, alpha_c),
            width=3 if is_last else 2,
        )
        cy_txt = by0 + 16
        for ln in cap_lines:
            tw, _ = _measure_text(draw, ln, f_cap)
            draw.text((bx0 + (bw - tw) // 2, cy_txt), ln, font=f_cap, fill=(*txt_pri, alpha_c))
            cy_txt += 34
    _ = txt_sec
    return frame


def _render_cue_frame(
    template: str,
    base: Image.Image,
    payload: dict[str, Any],
    style: dict[str, Any],
    t: float,
    dur: float,
) -> Image.Image:
    if template == "side_card":
        return _render_side_card_frame(base, payload, style, t, dur)
    if template == "kinetic_callout":
        return _render_kinetic_callout_frame(base, payload, style, t, dur)
    if template == "data_metric":
        return _render_data_metric_frame(base, payload, style, t, dur)
    if template == "dual_compare":
        return _render_dual_compare_frame(base, payload, style, t, dur)
    if template == "quote_card":
        return _render_quote_card_frame(base, payload, style, t, dur)
    return _render_timeline_chart_frame(base, payload, style, t, dur)


def render_packaging_cue_mp4(
    cue: dict[str, Any],
    style: dict[str, Any],
    out_path: Path,
    *,
    fps: int = 30,
) -> Path:
    """Render one structured packaging cue into a fast-seeking H.264 MP4."""
    ffmpeg = proxies.find_ffmpeg()
    if not ffmpeg:
        raise RuntimeError("未找到 ffmpeg，无法渲染动态包装素材。")

    template = str(cue.get("template") or "side_card")
    w = int(cue.get("width") or 640)
    h = int(cue.get("height") or 720)
    # Ensure even dimensions for yuv420p
    w = w - (w % 2)
    h = h - (h % 2)
    dur = max(1.5, min(10.0, float(cue.get("duration_sec") or 4.0)))
    total_frames = max(15, int(round(dur * fps)))
    payload = dict(cue.get("payload") or {})
    accent_hex = _accent_for_role(style, payload.get("accent_role"))

    out_path.parent.mkdir(parents=True, exist_ok=True)
    tmp_path = out_path.with_suffix(".tmp.mp4")

    base = _make_editorial_backdrop(w, h, style, accent_hex)

    cmd = [
        ffmpeg,
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "rgb24",
        "-s",
        f"{w}x{h}",
        "-r",
        str(fps),
        "-i",
        "pipe:0",
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-crf",
        "19",
        "-pix_fmt",
        "yuv420p",
        "-bf",
        "0",
        "-g",
        "15",
        "-movflags",
        "+faststart",
        str(tmp_path),
    ]
    proc = subprocess.Popen(
        cmd,
        stdin=subprocess.PIPE,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.PIPE,
    )
    assert proc.stdin is not None
    try:
        for fi in range(total_frames):
            t_sec = fi / float(fps)
            rgba = _render_cue_frame(template, base, payload, style, t_sec, dur)
            # Subtle exit fade on the final 0.25s for fullscreen cards
            if template not in ("side_card", "kinetic_callout") and t_sec > dur - 0.25:
                fade = _clamp01((dur - t_sec) / 0.25)
                if fade < 0.99:
                    arr = np.asarray(rgba.convert("RGB"), dtype=np.float32) * (0.25 + 0.75 * fade)
                    proc.stdin.write(arr.astype(np.uint8).tobytes())
                    continue
            proc.stdin.write(rgba.convert("RGB").tobytes())
        proc.stdin.close()
        stderr = proc.stderr.read().decode("utf-8", errors="ignore") if proc.stderr else ""
        if proc.stderr:
            proc.stderr.close()
        rc = proc.wait(timeout=60)
        if rc != 0 or not tmp_path.is_file() or tmp_path.stat().st_size < 1024:
            tmp_path.unlink(missing_ok=True)
            raise RuntimeError(f"包装动效渲染失败 (ffmpeg rc={rc}): {stderr[:200]}")
        os.replace(tmp_path, out_path)
    except Exception:
        try:
            proc.kill()
        except Exception:
            pass
        if proc.stderr:
            try:
                proc.stderr.close()
            except Exception:
                pass
        tmp_path.unlink(missing_ok=True)
        raise
    return out_path


def _cue_cache_key(cue: dict[str, Any], style_id: str, fps: int) -> str:
    body = json.dumps(
        {
            "v": 1,
            "style": style_id,
            "fps": fps,
            "template": cue.get("template"),
            "w": cue.get("width"),
            "h": cue.get("height"),
            "dur": round(float(cue.get("duration_sec") or 4.0), 1),
            "payload": cue.get("payload"),
        },
        ensure_ascii=False,
        sort_keys=True,
    )
    return hashlib.sha256(body.encode("utf-8")).hexdigest()[:16]


def _render_and_ingest_one(
    storage_obj: Any,
    cache_dir: Path,
    cue: dict[str, Any],
    style: dict[str, Any],
    fps: int,
) -> dict[str, Any]:
    style_id = str(style.get("id") or "xiaolin_dark")
    key = _cue_cache_key(cue, style_id, fps)
    tpl = str(cue.get("template") or "side_card")
    mp4_name = f"pkg_{tpl}_{key}.mp4"
    mp4_path = cache_dir / mp4_name
    if not mp4_path.is_file() or mp4_path.stat().st_size < 1024:
        render_packaging_cue_mp4(cue, style, mp4_path, fps=fps)

    # Reuse already-ingested file record when present
    existing = None
    try:
        for rec in storage_obj.list_files():
            if (rec.get("name") or rec.get("filename")) == mp4_name:
                existing = rec
                break
    except Exception:
        existing = None

    if existing is None:
        existing = storage_obj.ingest_local_file(mp4_path, filename=mp4_name, move=False)

    fname = existing.get("name") or existing.get("filename") or mp4_name
    result = dict(cue)
    result["file_id"] = existing["id"]
    result["filename"] = fname
    result["virtual_path"] = existing.get("virtual_path") or existing["path"]
    result["url"] = existing.get("url") or f"/api/v1/storage/files/{existing['id']}/{fname}"
    result["size"] = existing.get("bytes") or existing.get("size") or mp4_path.stat().st_size
    result["bin_name"] = "AI 包装"
    return result


def plan_and_render_auto_packaging(
    storage_obj: Any,
    *,
    project_id: str,
    title: str,
    start_ms: int,
    end_ms: int,
    style_id: str = "xiaolin_dark",
    srt: str = "",
    segments: list[dict[str, Any]] | None = None,
    advice_sentences: list[dict[str, Any]] | None = None,
    occupied_v2: list[Any] | None = None,
    occupied_v3: list[Any] | None = None,
    max_cues: int | None = None,
    fps: int = 30,
    shots_dir: Path | None = None,
) -> dict[str, Any]:
    """End-to-end Xiaolin auto-packaging pipeline: Blueprint -> Render MP4s -> Pair A2 SFX."""
    blueprint = packaging_blueprint.build_packaging_blueprint(
        storage_obj,
        project_id=project_id,
        title=title,
        start_ms=start_ms,
        end_ms=end_ms,
        style_id=style_id,
        srt=srt,
        segments=segments,
        advice_sentences=advice_sentences,
        occupied_v2=occupied_v2,
        occupied_v3=occupied_v3,
        max_cues=max_cues,
        shots_dir=shots_dir,
    )
    if not blueprint.get("ok"):
        return blueprint

    cues = blueprint.get("cues") or []
    if not cues:
        blueprint["placements"] = []
        blueprint["message"] = "当前 I/O 区间已被 V3 包装占满或没有可渲染的包装卡点。"
        return blueprint

    style = blueprint["style_bible"]
    cache_root = getattr(storage_obj, "projects_root", None) or getattr(storage_obj, "files_root", Path("."))
    cache_dir = Path(cache_root) / "_packaging_cache"
    cache_dir.mkdir(parents=True, exist_ok=True)

    # Pre-generate the distinct SFX presets once (fast & cached)
    sfx_by_preset: dict[str, dict[str, Any]] = {}
    needed_presets = sorted({str(c.get("sfx_preset") or "pop") for c in cues})
    for preset in needed_presets:
        try:
            sfx_by_preset[preset] = rough_cut.generate_sfx_asset(storage_obj, preset=preset)
        except Exception:
            pass

    # Render and ingest all cues in parallel (up to 3 concurrent ffmpeg workers)
    placements: list[dict[str, Any]] = []
    with ThreadPoolExecutor(max_workers=min(3, max(1, len(cues)))) as pool:
        futs = [pool.submit(_render_and_ingest_one, storage_obj, cache_dir, cue, style, fps) for cue in cues]
        for fut in futs:
            item = fut.result()
            sfx = sfx_by_preset.get(str(item.get("sfx_preset") or "pop"))
            if sfx:
                item["sfx_file_id"] = sfx.get("file_id") or ""
                item["sfx_filename"] = sfx.get("name") or sfx.get("filename") or ""
                item["sfx_virtual_path"] = sfx.get("virtual_path") or ""
                item["sfx_url"] = sfx.get("file_url") or sfx.get("url") or ""
                item["sfx_bytes"] = int(sfx.get("bytes") or 0)
            else:
                item["sfx_file_id"] = ""
                item["sfx_filename"] = ""
                item["sfx_virtual_path"] = ""
                item["sfx_url"] = ""
                item["sfx_bytes"] = 0
            placements.append(item)

    placements.sort(key=lambda x: float(x.get("timeline_start_sec") or 0.0))
    blueprint["placements"] = placements
    blueprint["rendered_count"] = len(placements)
    blueprint["sfx_presets_ready"] = sorted(sfx_by_preset.keys())
    return blueprint
