"""Xiaolin-style Packaging Blueprint analyzer & Style Bible engine (`MAJI-54`).

Learns from the Xiaolin Shuo packaging grammar (`learned_editing_playbook.json`,
3,515 real cases, and `Z:\\AI包装库\\shots` visual motion-graphics recipes) to
analyze a timeline I/O range and produce *structured, renderable* motion-graphics
packaging cues (not text-only advice) across 6 core templates:

  1. ``side_card``        (640x720 floating right/left info / person / concept card)
  2. ``kinetic_callout``  (1160x220 floating top highlighter & kinetic headline strip)
  3. ``data_metric``      (1920x1080 animated rolling big-number impact card)
  4. ``dual_compare``     (1920x1080 side-by-side light/dark contrast card)
  5. ``quote_card``       (1920x1080 authority editorial quote card with line reveal)
  6. ``timeline_chart``   (1920x1080 animated milestone timeline / trend curve)

Each cue includes:
  - exact timeline window (`timeline_start_sec`, `timeline_end_sec`, `duration_sec`),
  - structured template payload (numbers, bullets, left/right compare items, highlight word, nodes),
  - layout & native FilmCraft Motion keyframe metadata (`pos_x`, `pos_y`, `enter_x`, `enter_y`),
  - entry-aligned SFX preset (`pop`, `swish`, `whoosh`, `hit`) for A2 track,
  - matched reference shot from `Z:\\AI包装库\\shots` when available.
"""

from __future__ import annotations

import json
import os
from pathlib import Path
import re
from typing import Any

import auto_broll
import range_transcribe


DEFAULT_SHOTS_DIR = Path(os.environ.get("FILMCRAFT_PACKAGING_SHOTS_DIR") or r"Z:\AI包装库\shots")

STYLE_BIBLES: dict[str, dict[str, Any]] = {
    "xiaolin_dark": {
        "id": "xiaolin_dark",
        "name": "小林深色杂志",
        "en_name": "Xiaolin Editorial Dark",
        "bg_primary": "#0B1120",
        "bg_secondary": "#131C31",
        "card_bg": "#152038",
        "card_light_bg": "#F8FAFC",
        "card_border": "#2A3A5C",
        "grid_color": "#1C2942",
        "text_primary": "#F8FAFC",
        "text_secondary": "#94A3B8",
        "text_dark": "#0F172A",
        "text_dark_muted": "#475569",
        "accent_gold": "#F59E0B",
        "accent_cyan": "#38BDF8",
        "accent_red": "#EF4444",
        "accent_green": "#10B981",
        "highlighter": "#FACC15",
        "highlighter_text": "#0F172A",
    },
    "editorial_paper": {
        "id": "editorial_paper",
        "name": "白底极简对比",
        "en_name": "Editorial Paper Contrast",
        "bg_primary": "#F6F4EE",
        "bg_secondary": "#ECE9E0",
        "card_bg": "#FFFFFF",
        "card_light_bg": "#111827",
        "card_border": "#D6D3C9",
        "grid_color": "#E4E1D6",
        "text_primary": "#111827",
        "text_secondary": "#4B5563",
        "text_dark": "#F8FAFC",
        "text_dark_muted": "#CBD5E1",
        "accent_gold": "#D97706",
        "accent_cyan": "#2563EB",
        "accent_red": "#DC2626",
        "accent_green": "#059669",
        "highlighter": "#FDE047",
        "highlighter_text": "#111827",
    },
    "tech_slate": {
        "id": "tech_slate",
        "name": "科技冷蓝档案",
        "en_name": "Tech Slate Archive",
        "bg_primary": "#070B14",
        "bg_secondary": "#0F172A",
        "card_bg": "#101B2E",
        "card_light_bg": "#EEF6FF",
        "card_border": "#1E3A5F",
        "grid_color": "#13233A",
        "text_primary": "#F1F5F9",
        "text_secondary": "#93C5FD",
        "text_dark": "#0B1120",
        "text_dark_muted": "#334155",
        "accent_gold": "#FBBF24",
        "accent_cyan": "#06B6D4",
        "accent_red": "#F43F5E",
        "accent_green": "#34D399",
        "highlighter": "#22D3EE",
        "highlighter_text": "#082F49",
    },
}

TEMPLATE_LABELS: dict[str, str] = {
    "side_card": "侧边资料浮窗",
    "kinetic_callout": "荧光笔花字条",
    "data_metric": "大数字冲击卡",
    "dual_compare": "双栏反差对比",
    "quote_card": "权威金句卡",
    "timeline_chart": "时间轴趋势图",
}

TEMPLATE_SFX: dict[str, str] = {
    "side_card": "swish",
    "kinetic_callout": "pop",
    "data_metric": "hit",
    "dual_compare": "whoosh",
    "quote_card": "hit",
    "timeline_chart": "pop",
}

TEMPLATE_CANVAS: dict[str, tuple[int, int, str, float, float, float, float]] = {
    # template -> (width, height, layout_mode, pos_x, pos_y, enter_x, enter_y)
    # Note: side_card (640x720) and kinetic_callout (1160x220) have shorter side <= 720px,
    # so 720p proxy generation keeps exact native pixel dimensions in both Original & Proxy modes!
    "side_card": (640, 720, "side_right", 1560.0, 520.0, 2260.0, 520.0),
    "kinetic_callout": (1160, 220, "banner_top", 960.0, 168.0, 960.0, -130.0),
    "data_metric": (1920, 1080, "fullscreen", 960.0, 540.0, 960.0, 540.0),
    "dual_compare": (1920, 1080, "fullscreen", 960.0, 540.0, 960.0, 540.0),
    "quote_card": (1920, 1080, "fullscreen", 960.0, 540.0, 960.0, 540.0),
    "timeline_chart": (1920, 1080, "fullscreen", 960.0, 540.0, 960.0, 540.0),
}

_NUMBER_RE = re.compile(
    r"(?P<prefix>[$￥¥约近超高达逾+]?)\s*"
    r"(?P<num>\d{1,4}(?:[.,]\d{1,2})?)\s*"
    r"(?P<unit>%|％|倍|亿(?:美元|元|人|次)?|万(?:美元|元|人|年|次)?|千|岁|年|个月|天|小时|分钟|秒|美元|人民币|元|GB|TB|B|M|K|次|个|种|项)"
)
_YEAR_RE = re.compile(r"\b(19\d{2}|20\d{2}|21\d{2})\b|(19\d{2}|20\d{2}|21\d{2})年")
_CONTRAST_RE = re.compile(
    r"(但是|然而|相反|可是|其实|不是.+?而是|一方面.+?另一方面|一边.+?一边|前者.+?后者|以前.+?现在|过去.+?如今|传统.+?(?:AI|现代|新)|对比|相比|反差|区别)"
)
_QUOTE_RE = re.compile(
    r"(教授|博士|科学家|创始人|CEO|院士|专家|学者|研究员|论文|期刊|Nature|Science|"
    r"马斯克|辛克莱|库兹韦尔|奥特曼|霍金|图灵|达利欧|戴蒙|巴菲特|提出|预测|警告|认为|说过|指出|表示)"
)
_TIMELINE_RE = re.compile(
    r"(第一.*第二|第一步.*第二步|首先.*(?:接着|然后|最后)|历史|演进|阶段|趋势|飙升|增长|暴跌|曲线|时间轴|里程碑|从\d{4}|到\d{4})"
)
_QUESTION_RE = re.compile(r"(为什么|难道|换句话说|核心问题|关键在于|真相是|可怕的是|问题来了|真正|本质上|意味着|[?？])")
_CONCEPT_RE = re.compile(
    r"(AI|人工智能|基因|端粒|意识|大脑|算法|模型|芯片|细胞|衰老|逆转|上传|永生|蛋白|"
    r"CRISPR|AlphaFold|Neuralink|OpenAI|GPT|数字|量子|克隆|器官|干细胞|纳米|通胀|利率|国债|经济|技术|机制|原理|概念|系统)"
)
_ALERT_WORDS = ("死", "危", "跌", "降", "失控", "警告", "风险", "成本", "崩溃", "衰老", "局限", "可怕", "骗", "泡沫")
_POSITIVE_WORDS = ("突破", "增长", "逆转", "翻倍", "成功", "永生", "延长", "领先", "革新", "治愈", "效率", "飞跃")
_SPLIT_PUNCT_RE = re.compile(r"[，,。！？!?;；：:\n]+")

_SHOTS_CACHE: list[dict[str, Any]] | None = None


def get_style_bible(style_id: str | None) -> dict[str, Any]:
    key = (style_id or "xiaolin_dark").strip().lower()
    return dict(STYLE_BIBLES.get(key) or STYLE_BIBLES["xiaolin_dark"])


def list_style_bibles() -> list[dict[str, str]]:
    return [
        {"id": v["id"], "name": v["name"], "en_name": v["en_name"]}
        for v in STYLE_BIBLES.values()
    ]


def _load_reference_shots(shots_dir: Path | None = None) -> list[dict[str, Any]]:
    global _SHOTS_CACHE
    target = shots_dir or DEFAULT_SHOTS_DIR
    if shots_dir is None and _SHOTS_CACHE is not None:
        return _SHOTS_CACHE
    items: list[dict[str, Any]] = []
    if target.is_dir():
        for entry in sorted(target.iterdir()):
            sj = entry / "shot.json"
            if not sj.is_file():
                continue
            try:
                raw = json.loads(sj.read_text(encoding="utf-8"))
            except (OSError, ValueError):
                continue
            if not isinstance(raw, dict):
                continue
            blob = " ".join(
                [
                    str(raw.get("id") or ""),
                    str(raw.get("name") or ""),
                    " ".join(str(t) for t in (raw.get("tags") or [])),
                    str(raw.get("use_when") or ""),
                    " ".join(str(m) for m in (raw.get("observed_motion") or [])),
                ]
            ).lower()
            items.append(
                {
                    "id": str(raw.get("id") or entry.name),
                    "name": str(raw.get("name") or entry.name),
                    "tags": [str(t) for t in (raw.get("tags") or [])[:4]],
                    "use_when": str(raw.get("use_when") or ""),
                    "motion_hint": "；".join(str(m) for m in (raw.get("observed_motion") or [])[:2]),
                    "blob": blob,
                }
            )
    if shots_dir is None:
        _SHOTS_CACHE = items
    return items


_TEMPLATE_SHOT_KEYWORDS: dict[str, tuple[str, ...]] = {
    "side_card": ("人物", "卡片", "标注", "注释", "档案", "术语", "资料", "名条", "card", "profile", "dossier"),
    "kinetic_callout": ("画面出字", "动态排版", "口播短语", "高亮", "关键词", "标题", "keyword", "phrase", "highlight"),
    "data_metric": ("数字", "人均", "总量", "成本", "占比", "数据", "换算", "number", "cost", "metric"),
    "dual_compare": ("两项", "对比", "分支", "并列", "正反", "选择", "two", "side-by-side", "branch", "compare"),
    "quote_card": ("观点", "引述", "评论", "原话", "署名", "作者", "opinion", "quote", "excerpt", "paper"),
    "timeline_chart": ("折线", "柱状", "时间", "趋势", "进度", "里程碑", "坐标", "timeline", "trend", "bar-chart", "progress"),
}


def match_reference_shot(
    template: str,
    text: str,
    shots_dir: Path | None = None,
) -> dict[str, str]:
    """Match a curated reference shot from Z:\\AI包装库\\shots for this packaging cue."""
    shots = _load_reference_shots(shots_dir)
    if not shots:
        return {"id": "", "name": "", "motion_hint": ""}
    tpl_keys = _TEMPLATE_SHOT_KEYWORDS.get(template, ())
    text_toks = [t.lower() for t in auto_broll._extract_tokens(text) if len(t) >= 2]
    best = None
    best_score = -1.0
    for s in shots:
        blob = s["blob"]
        score = 0.0
        for kw in tpl_keys:
            if kw in blob:
                score += 2.2
        for tok in text_toks[:12]:
            if tok in blob:
                score += 1.0
        if score > best_score:
            best_score = score
            best = s
    if not best or best_score <= 0.5:
        return {"id": "", "name": "", "motion_hint": ""}
    return {
        "id": best["id"],
        "name": best["name"],
        "motion_hint": best["motion_hint"],
    }


def _clean_clause(text: str, max_len: int = 24) -> str:
    s = re.sub(r"\s+", " ", (text or "").strip())
    s = s.strip("，,。！？!?;；：:、\"'“”‘’()（）[]【】")
    if len(s) > max_len:
        s = s[: max_len - 1].rstrip() + "…"
    return s


def _clauses(text: str) -> list[str]:
    parts = [_clean_clause(p, 48) for p in _SPLIT_PUNCT_RE.split(text or "")]
    return [p for p in parts if len(p) >= 2]


def _pick_accent_role(text: str) -> str:
    if any(w in text for w in _ALERT_WORDS):
        return "alert"
    if any(w in text for w in _POSITIVE_WORDS):
        return "positive"
    return "gold"


def _extract_data_metric(text: str, title_fallback: str) -> dict[str, Any] | None:
    m = _NUMBER_RE.search(text or "")
    if not m:
        return None
    raw_num = m.group("num").replace(",", "")
    try:
        val = float(raw_num)
    except ValueError:
        return None
    prefix = m.group("prefix") or ""
    unit = m.group("unit") or ""
    # Skip trivial single-digit counters like "1个" unless it is a percentage/multiplier/age/money
    if val <= 3 and unit in ("个", "次", "种", "项", "天"):
        return None
    cls = _clauses(text)
    headline = _clean_clause(cls[0] if cls else title_fallback, 18)
    context = _clean_clause(" · ".join(cls[1:3]) if len(cls) > 1 else text, 34)
    decimals = len(raw_num.split(".")[1]) if "." in raw_num else 0
    return {
        "badge": "核心数据",
        "prefix": prefix,
        "target_value": val,
        "decimals": decimals,
        "unit": unit,
        "display_number": f"{prefix}{m.group('num')}{unit}",
        "headline": headline or "关键量化指标",
        "context": context or headline,
        "accent_role": _pick_accent_role(text),
    }


def _extract_dual_compare(text: str, title_fallback: str) -> dict[str, Any] | None:
    if not _CONTRAST_RE.search(text or ""):
        return None
    # Try splitting around explicit contrast pivots
    pivot_re = re.compile(r"(?:但是|然而|可是|而是|另一方面|相反|而不是|相比之下|却|反观)")
    chunks = [c.strip() for c in pivot_re.split(text, maxsplit=1) if c.strip()]
    if len(chunks) == 2:
        left_raw, right_raw = chunks[0], chunks[1]
    else:
        cls = _clauses(text)
        if len(cls) < 2:
            return None
        mid = max(1, len(cls) // 2)
        left_raw = "，".join(cls[:mid])
        right_raw = "，".join(cls[mid:])
    left_pts = [_clean_clause(c, 18) for c in _clauses(left_raw)[:3]] or [_clean_clause(left_raw, 18)]
    right_pts = [_clean_clause(c, 18) for c in _clauses(right_raw)[:3]] or [_clean_clause(right_raw, 18)]
    return {
        "badge": "关键对比",
        "title": _clean_clause(title_fallback or "核心反差对照", 20),
        "left_label": "传统认知 / 现状",
        "left_points": left_pts[:3],
        "right_label": "核心转折 / 真相",
        "right_points": right_pts[:3],
        "verdict": _clean_clause(right_pts[-1] if right_pts else text, 26),
        "accent_role": _pick_accent_role(right_raw),
    }


def _extract_timeline_chart(text: str, title_fallback: str) -> dict[str, Any] | None:
    years = [m.group(1) or m.group(2) for m in _YEAR_RE.finditer(text or "")]
    years = list(dict.fromkeys(y for y in years if y))
    cls = _clauses(text)
    if len(years) >= 2:
        nodes = []
        n = min(4, len(years))
        for idx, yr in enumerate(years[:n]):
            cap = _clean_clause(cls[min(idx, len(cls) - 1)] if cls else f"{yr} 节点", 16)
            val = round(0.28 + 0.62 * (idx / max(1, n - 1)), 2)
            nodes.append({"label": f"{yr}年", "caption": cap, "value": val})
        return {
            "badge": "演进时间轴",
            "title": _clean_clause(title_fallback or "关键演进脉络", 20),
            "mode": "timeline",
            "nodes": nodes,
            "accent_role": _pick_accent_role(text),
        }
    if _TIMELINE_RE.search(text or "") and len(cls) >= 2:
        step_tags = ["阶段 01", "阶段 02", "阶段 03", "阶段 04"]
        n = min(4, max(3, len(cls)))
        nodes = []
        for idx in range(min(n, len(cls))):
            val = round(0.30 + 0.60 * (idx / max(1, min(n, len(cls)) - 1)), 2)
            nodes.append(
                {
                    "label": step_tags[idx],
                    "caption": _clean_clause(cls[idx], 16),
                    "value": val,
                }
            )
        return {
            "badge": "趋势演进",
            "title": _clean_clause(cls[0] if cls else title_fallback, 20),
            "mode": "trend_curve",
            "nodes": nodes,
            "accent_role": _pick_accent_role(text),
        }
    return None


def _extract_quote_card(text: str, title_fallback: str) -> dict[str, Any] | None:
    m = _QUOTE_RE.search(text or "")
    if not m:
        return None
    hit = m.group(1)
    speaker = hit if hit in ("马斯克", "辛克莱", "库兹韦尔", "奥特曼", "霍金", "图灵", "达利欧", "戴蒙", "巴菲特") else ""
    if not speaker:
        # Try pulling 2-6 chars immediately before role word
        pre_m = re.search(rf"([\u4e00-\u9fffA-Za-z·]{{2,8}})\s*{re.escape(hit)}", text)
        speaker = pre_m.group(1) if pre_m else (title_fallback[:8] or "前沿观点")
    role = hit if hit != speaker else "核心观点人物"
    cls = _clauses(text)
    lines = [_clean_clause(c, 22) for c in cls[:3]]
    if not lines:
        lines = [_clean_clause(text, 22)]
    return {
        "badge": "权威引述",
        "speaker_name": _clean_clause(speaker, 14),
        "speaker_role": _clean_clause(role, 16),
        "quote_lines": lines[:3],
        "source_tag": "精选原话 · 重点摘录",
        "accent_role": _pick_accent_role(text),
    }


def _extract_side_card(text: str, title_fallback: str, side: str = "side_right") -> dict[str, Any]:
    cls = _clauses(text)
    m = _CONCEPT_RE.search(text or "")
    badge = "核心概念" if m else "背景资料"
    if m and cls:
        term = m.group(1)
        head = next((c for c in cls if term.lower() in c.lower()), cls[0])
        title = _clean_clause(head, 16)
    else:
        title = _clean_clause(cls[0] if cls else title_fallback, 16)
    bullets = [_clean_clause(c, 20) for c in cls[1:4] if c != title]
    if not bullets:
        bullets = [_clean_clause(text, 22)]
    return {
        "badge": badge,
        "title": title or "核心要点",
        "bullets": bullets[:3],
        "footer_tag": _clean_clause(title_fallback or "MAJI TV 资料卡", 18),
        "side": side,
        "accent_role": _pick_accent_role(text),
    }


def _extract_kinetic_callout(text: str, index_num: int) -> dict[str, Any]:
    cls = _clauses(text)
    # Pick the punchiest clause (preferring question or short strong phrase)
    best = next((c for c in cls if _QUESTION_RE.search(c)), None) or (cls[0] if cls else _clean_clause(text, 20))
    headline = _clean_clause(best, 20)
    # Pick a highlight keyword inside headline
    kw_m = _NUMBER_RE.search(headline) or _CONCEPT_RE.search(headline) or _QUESTION_RE.search(headline)
    if kw_m:
        highlight = kw_m.group(0).strip()
    elif len(headline) >= 6:
        highlight = headline[-min(5, len(headline) // 2) :]
    else:
        highlight = headline
    kicker = "核心追问" if _QUESTION_RE.search(text or "") else f"KEY POINT · {index_num:02d}"
    return {
        "kicker": kicker,
        "headline": headline or "核心结论",
        "highlight_word": highlight,
        "accent_role": _pick_accent_role(text),
    }


def _overlaps_any(start_s: float, end_s: float, intervals: list[tuple[float, float]], pad: float = 0.25) -> bool:
    for a, b in intervals:
        if start_s < b + pad and end_s > a - pad:
            return True
    return False


def _parse_intervals(raw: Any) -> list[tuple[float, float]]:
    out: list[tuple[float, float]] = []
    if not isinstance(raw, list):
        return out
    for item in raw:
        if isinstance(item, (list, tuple)) and len(item) >= 2:
            try:
                a, b = float(item[0]), float(item[1])
                if b > a:
                    out.append((a, b))
            except (TypeError, ValueError):
                continue
        elif isinstance(item, dict):
            try:
                a = float(item.get("start_sec") or item.get("start") or 0.0)
                b = float(item.get("end_sec") or item.get("end") or 0.0)
                if b > a:
                    out.append((a, b))
            except (TypeError, ValueError):
                continue
    return out


def _choose_template_and_payload(
    text: str,
    title: str,
    *,
    in_v2_broll: bool,
    last_template: str,
    cue_index: int,
    side_toggle: int,
    advice_technique: str = "",
) -> tuple[str, dict[str, Any]]:
    """Select the most fitting Xiaolin packaging template & structured payload for a beat."""
    side = "side_right" if (side_toggle % 2 == 0) else "side_left"

    # Extract all candidate structured payloads
    data_pl = _extract_data_metric(text, title)
    compare_pl = _extract_dual_compare(text, title)
    timeline_pl = _extract_timeline_chart(text, title)
    quote_pl = _extract_quote_card(text, title)
    side_pl = _extract_side_card(text, title, side=side)
    callout_pl = _extract_kinetic_callout(text, cue_index + 1)

    # If V2 B-roll is already playing at this beat, strongly prefer floating overlays
    # (`kinetic_callout` or `side_card`) so we enrich rather than hide V2 footage!
    candidates: list[tuple[float, str, dict[str, Any]]] = []
    if data_pl is not None:
        score = 9.5 + (2.0 if advice_technique == "motion_graphics" else 0.0)
        if in_v2_broll:
            score -= 3.2
        candidates.append((score, "data_metric", data_pl))
    if compare_pl is not None:
        score = 9.0 + (1.8 if advice_technique == "motion_graphics" else 0.0)
        if in_v2_broll:
            score -= 3.2
        candidates.append((score, "dual_compare", compare_pl))
    if timeline_pl is not None:
        score = 8.8 + (1.8 if advice_technique == "motion_graphics" else 0.0)
        if in_v2_broll:
            score -= 3.2
        candidates.append((score, "timeline_chart", timeline_pl))
    if quote_pl is not None:
        score = 8.4 + (1.6 if advice_technique == "pip_overlay_card" else 0.0)
        if in_v2_broll:
            score -= 2.8
        candidates.append((score, "quote_card", quote_pl))

    # Floating overlays always available & shine over host OR V2 B-roll
    side_score = 7.4 + (2.0 if _CONCEPT_RE.search(text or "") else 0.0) + (1.8 if advice_technique == "pip_overlay_card" else 0.0)
    if in_v2_broll:
        side_score += 0.6
    candidates.append((side_score, "side_card", side_pl))

    callout_score = 7.2 + (2.2 if _QUESTION_RE.search(text or "") else 0.0) + (1.8 if advice_technique == "ae_kinetic_text" else 0.0)
    if in_v2_broll:
        callout_score += 1.4
    candidates.append((callout_score, "kinetic_callout", callout_pl))

    # Apply anti-consecutive-repeat penalty so consecutive beats feel dynamically varied
    adjusted: list[tuple[float, str, dict[str, Any]]] = []
    for sc, tpl, pl in candidates:
        if tpl == last_template:
            sc -= 3.5
        adjusted.append((sc, tpl, pl))
    adjusted.sort(key=lambda x: x[0], reverse=True)
    _, chosen_tpl, chosen_pl = adjusted[0]
    return chosen_tpl, chosen_pl


def build_packaging_blueprint(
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
    shots_dir: Path | None = None,
) -> dict[str, Any]:
    """Analyze the I/O transcript and produce a complete Xiaolin Packaging Blueprint."""
    start_sec = max(0.0, float(start_ms) / 1000.0)
    end_sec = max(start_sec, float(end_ms) / 1000.0)
    span_sec = end_sec - start_sec
    if span_sec < 1.0:
        return {
            "ok": False,
            "error": "请先在时间轴上标记至少 1 秒的入/出点（I / O）或选中片段。",
            "style_bible": get_style_bible(style_id),
            "cues": [],
        }

    style = get_style_bible(style_id)
    v2_intervals = _parse_intervals(occupied_v2)
    v3_intervals = _parse_intervals(occupied_v3)

    # 1. Obtain transcript (reuse SRT if provided, else cached GPU Whisper ASR!)
    srt_text = (srt or "").strip()
    transcript_source = "captions" if srt_text else "none"
    if not srt_text and segments:
        try:
            srt_text = (range_transcribe.transcribe_range(storage_obj, segments, start_ms, end_ms) or "").strip()
            if srt_text:
                transcript_source = "whisper"
        except Exception:
            srt_text = ""

    # 2. Extract speech beats using dynamic cadence scaled by span
    if max_cues is None:
        dynamic_max = max(2, min(24, int(round(span_sec / 22.0))))
    else:
        dynamic_max = max(1, min(36, int(max_cues)))

    beats: list[dict[str, Any]] = []
    if srt_text or advice_sentences:
        raw_beats = auto_broll._build_visual_beats(
            start_sec=start_sec,
            end_sec=end_sec,
            srt_text=srt_text,
            advice_sentences=advice_sentences or [],
            max_beats=dynamic_max + 8,
            occupied_v2=v3_intervals,
        )
        for rb in raw_beats:
            b0 = float(rb.get("timeline_start_sec") or start_sec)
            bd = float(rb.get("duration_sec") or 4.2)
            txt = str(rb.get("spoken_text") or "").strip()
            if txt:
                beats.append({"start_sec": b0, "end_sec": min(end_sec, b0 + bd), "text": txt})

    if not beats:
        # Synthetic evenly spaced beats fallback using project title
        n_syn = min(3, max(1, int(span_sec // 12) + 1))
        step = span_sec / float(n_syn)
        for i in range(n_syn):
            b0 = start_sec + i * step + 0.5
            b1 = min(end_sec, b0 + 4.5)
            if b1 - b0 >= 2.0:
                beats.append({"start_sec": b0, "end_sec": b1, "text": title or "核心要点解读"})

    # Map advice technique hints by timestamp for richer classification
    advice_hints: list[tuple[float, float, str]] = []
    for s in (advice_sentences or []):
        try:
            a0 = float(s.get("start_ms", 0)) / 1000.0
            a1 = float(s.get("end_ms", 0)) / 1000.0
            tech = str(s.get("technique") or "")
            if a1 > a0 and tech:
                advice_hints.append((a0, a1, tech))
        except (TypeError, ValueError):
            continue

    cues: list[dict[str, Any]] = []
    occupied = list(v3_intervals)
    last_tpl = ""
    side_toggle = 0

    for beat in beats:
        if len(cues) >= dynamic_max:
            break
        b_start = max(start_sec, float(beat.get("start_sec") or start_sec))
        raw_dur = float(beat.get("end_sec") or (b_start + 4.5)) - b_start
        dur = max(3.2, min(6.0, raw_dur if raw_dur >= 2.5 else 4.2))
        b_end = min(end_sec, b_start + dur)
        if b_end - b_start < 2.2:
            continue
        if _overlaps_any(b_start, b_end, occupied, pad=0.4):
            continue

        text = str(beat.get("text") or "").strip()
        in_v2 = _overlaps_any(b_start, b_end, v2_intervals, pad=0.0)
        advice_tech = str(beat.get("technique") or "")
        if not advice_tech and advice_hints:
            for a0, a1, tech in advice_hints:
                if b_start < a1 and b_end > a0:
                    advice_tech = tech
                    break

        tpl, payload = _choose_template_and_payload(
            text,
            title or "核心主题",
            in_v2_broll=in_v2,
            last_template=last_tpl,
            cue_index=len(cues),
            side_toggle=side_toggle,
            advice_technique=advice_tech,
        )
        if tpl == "side_card":
            side_toggle += 1
        last_tpl = tpl

        w, h, layout_mode, pos_x, pos_y, enter_x, enter_y = TEMPLATE_CANVAS[tpl]
        if tpl == "side_card" and payload.get("side") == "side_left":
            layout_mode = "side_left"
            pos_x = 360.0
            enter_x = -340.0

        ref_shot = match_reference_shot(tpl, text, shots_dir=shots_dir)
        sfx_preset = TEMPLATE_SFX.get(tpl, "pop")
        summary_title = (
            payload.get("display_number")
            or payload.get("headline")
            or payload.get("title")
            or payload.get("speaker_name")
            or TEMPLATE_LABELS[tpl]
        )

        cue = {
            "index": len(cues) + 1,
            "template": tpl,
            "template_label": TEMPLATE_LABELS[tpl],
            "summary": _clean_clause(str(summary_title), 26),
            "speech_text": _clean_clause(text, 64),
            "timeline_start_sec": round(b_start, 3),
            "timeline_end_sec": round(b_end, 3),
            "duration_sec": round(b_end - b_start, 3),
            "width": w,
            "height": h,
            "layout_mode": layout_mode,
            "pos_x": pos_x,
            "pos_y": pos_y,
            "enter_x": enter_x,
            "enter_y": enter_y,
            "sfx_preset": sfx_preset,
            "over_v2_broll": in_v2,
            "reference_shot_id": ref_shot["id"],
            "reference_shot_name": ref_shot["name"],
            "reference_motion_hint": ref_shot["motion_hint"],
            "payload": payload,
        }
        cues.append(cue)
        occupied.append((b_start, b_end))

    template_counts: dict[str, int] = {}
    for c in cues:
        t = c["template"]
        template_counts[t] = template_counts.get(t, 0) + 1

    return {
        "ok": True,
        "project_id": project_id,
        "title": title,
        "start_sec": round(start_sec, 3),
        "end_sec": round(end_sec, 3),
        "style_bible": style,
        "transcript_source": transcript_source,
        "cue_count": len(cues),
        "template_counts": template_counts,
        "cues": cues,
    }
