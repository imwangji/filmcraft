"""Whole-project media source planner for FilmCraft MAJI TV.

Analyzes an entire project's script/SRT and recommends concrete, real-world
movies, documentaries, YouTube/Bilibili public videos, and public interviews/talks
to download into the local FilmLibrary (`Z:\\FilmLibrary\\Films`, http://127.0.0.1:8765)
before searching for individual shots.
"""

from __future__ import annotations

from collections import OrderedDict
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import re
import secrets
import threading
from typing import Any
from urllib.error import HTTPError, URLError
from urllib.request import ProxyHandler, Request, build_opener, urlopen

import gateway

DEFAULT_FILM_LIBRARY_URL = "http://127.0.0.1:8765"
DEFAULT_FILM_LIBRARY_DIR = r"Z:\FilmLibrary\Films"
MAX_SCRIPT_CHARS = 18_000
MAX_CACHED_PLANS = 32

_PLAN_LOCK = threading.Lock()
_CACHED_PLANS: OrderedDict[str, dict[str, Any]] = OrderedDict()

CATEGORY_KEYS = ("movies", "documentaries", "youtube_videos", "interviews_talks")
CATEGORY_LABELS = {
    "movies": "电影 / 剧集",
    "documentaries": "纪录片 / 科普片",
    "youtube_videos": "YouTube / 公开视频",
    "interviews_talks": "公开采访 / 演讲 / 新闻",
}


def _film_library_url() -> str:
    return (os.environ.get("FILMCRAFT_FILM_LIBRARY_URL") or DEFAULT_FILM_LIBRARY_URL).strip().rstrip("/")


def _film_library_dir() -> str:
    return (os.environ.get("FILMCRAFT_FILM_LIBRARY_DIR") or DEFAULT_FILM_LIBRARY_DIR).strip()


def fetch_local_film_library() -> dict[str, Any]:
    """Query the local FilmLibrary (`127.0.0.1:8765/api/status`) for already-indexed films."""
    base = _film_library_url()
    films_dir = _film_library_dir()
    opener = build_opener(ProxyHandler({}), gateway.NoRedirect())
    try:
        with opener.open(f"{base}/api/status", timeout=3) as resp:
            data = json.loads(resp.read().decode("utf-8"))
        names: list[str] = []
        for entry in data.get("films") or []:
            if isinstance(entry, dict):
                raw_path = str(entry.get("path") or "").strip()
                if raw_path:
                    names.append(raw_path)
        return {
            "online": True,
            "url": base,
            "films_dir": films_dir,
            "film_count": int(data.get("film_count") or len(names)),
            "films": names,
        }
    except Exception:
        pass

    # Fallback: read folder names directly if local directory is mounted
    names = []
    root = Path(films_dir)
    if root.is_dir():
        try:
            for child in root.iterdir():
                if not child.name.startswith((".", "_")):
                    names.append(child.name)
        except OSError:
            pass
    return {
        "online": False,
        "url": base,
        "films_dir": films_dir,
        "film_count": len(names),
        "films": names,
    }


def _normalize_match_text(text: str) -> str:
    return re.sub(r"[\s《》〈〉「」『』\[\]()（）:：\-_·.,，。!?！？'\"/\\]+", "", (text or "").lower())


def match_local_film(title: str, search_query: str, local_films: list[str]) -> str | None:
    """Return the matched local FilmLibrary film path if this title appears already indexed."""
    if not local_films:
        return None
    candidates: list[str] = []
    # Extract Chinese title inside 《...》 and parenthesized English title as separate match tokens.
    for m in re.findall(r"《([^》]{2,40})》", title or ""):
        candidates.append(m)
    for m in re.findall(r"[（(]([^()（）]{3,50})[）)]", title or ""):
        candidates.append(re.sub(r",?\s*\d{4}.*$", "", m).strip())
    stripped = re.sub(r"[（(][^()（）]*[）)]", "", title or "").strip()
    if len(stripped) >= 2:
        candidates.append(stripped)
    if search_query and len(search_query.strip()) >= 4:
        candidates.append(search_query.strip())

    norm_candidates = [_normalize_match_text(c) for c in candidates]
    norm_candidates = [c for c in norm_candidates if len(c) >= 2]
    if not norm_candidates:
        return None

    for film in local_films:
        norm_film = _normalize_match_text(film)
        if not norm_film:
            continue
        for cand in norm_candidates:
            if len(cand) >= 3 and cand in norm_film:
                return film
            if len(cand) == 2 and any("\u4e00" <= ch <= "\u9fff" for ch in cand) and cand in norm_film:
                return film
    return None


def condense_script_for_prompt(text: str, max_chars: int = MAX_SCRIPT_CHARS) -> str:
    """Preserve timeline coverage across the whole script if it exceeds `max_chars`."""
    cleaned = (text or "").strip()
    if len(cleaned) <= max_chars:
        return cleaned
    # Keep evenly spaced blocks across the full timeline so intro, middle, and ending are all represented.
    lines = cleaned.splitlines()
    if len(lines) <= 40:
        return cleaned[:max_chars]
    chunk_size = 12
    chunks = ["\n".join(lines[i : i + chunk_size]) for i in range(0, len(lines), chunk_size)]
    keep_budget = max_chars - 200
    step = max(1, len(chunks) // max(1, keep_budget // 450))
    selected: list[str] = []
    used = 0
    for idx in range(0, len(chunks), step):
        part = chunks[idx]
        if used + len(part) + 2 > keep_budget:
            break
        selected.append(part)
        used += len(part) + 2
    if chunks[-1] not in selected and used + len(chunks[-1]) <= max_chars:
        selected.append(chunks[-1])
    return "\n...\n".join(selected)


def _build_prompt(title: str, script_text: str, local_films: list[str]) -> tuple[str, str]:
    system_prompt = (
        "你是顶级中文深度科普/商业/人物解读频道（如小Lin说、影视飓风、何同学、食贫道）的资深素材统筹与前期资料导演。"
        "剪辑师在逐句搜素材之前，需要一份针对【整部影片】的「建议下载片单」，把整期视频最值得下载存进本地「电影镜头库」"
        "的真实片源一次性列出来（包含：电影/剧集、纪录片/科普片、YouTube/公开演示视频、真实人物采访/演讲/新闻发布会）。\n"
        "严格铁律：\n"
        "1. 100% 真实可查：必须是 IMDb / 豆瓣 / Netflix / BBC / NHK / PBS / YouTube / TED / 播客中真实存在的具体作品！\n"
        "   - 严禁编造《AI与生命科学》《基因编辑的未来》《永生的科学》《未来医学的展望》这类听起来像概括句的假片名！\n"
        "   - movies 必须是真实故事电影或剧集（例如《超体》(Lucy, 2014)、《千钧一发》(Gattaca, 1997)、《返老还童》(2008)、《银翼杀手2049》(2017)等），绝不能把纪录片放进 movies！\n"
        "   - documentaries 必须写明真实出品方（如 BBC / Netflix / PBS NOVA / NHK / 央视）与真实片名和年份（例如 BBC《细胞》(The Cell, 2009)、Netflix《非自然选择》(Unnatural Selection, 2019)、《阿尔法狗》(AlphaGo, 2017)）。\n"
        "   - youtube_videos 必须写明真实频道名或官方机构（如 Kurzgesagt、Veritasium、Google DeepMind、Bryan Johnson、TED-Ed、OpenAI 等）与具体视频主题/标题。\n"
        "   - interviews_talks 必须写明具体真实人物 + 具体节目/平台（如 Huberman Lab 访谈 David Sinclair、Lex Fridman 访谈 Demis Hassabis / Sam Altman、TED 演讲等）。\n"
        "2. 精准贴合口播文稿中的具体人物、公司、实验、历史典故、比喻和情绪节点；每部片源必须写清楚【具体要从里面剪什么镜头】以及覆盖文稿的【时间码】（若输入含时间码，请直接引用如 00:00:10 或 00:05:20；若为纯文本则留空数组）。\n"
        "3. 每类精选 3~6 部最值得下载的高复用片源（宁缺毋滥）；覆盖多个核心段落的标 priority='must'，其余标 'recommended'。\n"
        "4. 必须严格输出合法 JSON 对象，不要包含 Markdown 代码块或任何额外解释文字。"
    )
    existing_note = (
        "用户本地电影镜头库中已入库的影片（若恰好高度匹配，可优先推荐并提醒可直接搜索）：\n"
        + "\n".join(f"- {f}" for f in local_films[:30])
        if local_films
        else "用户本地电影镜头库目前暂无相关成片。"
    )
    condensed = condense_script_for_prompt(script_text)
    user_prompt = (
        f"工程标题：{title}\n\n"
        f"{existing_note}\n\n"
        f"整片口播稿 / SRT 字幕如下：\n{condensed}\n\n"
        "请严格按以下 JSON 结构返回：\n"
        "{\n"
        '  "core_themes": ["核心视觉主题1", "核心视觉主题2", "核心视觉主题3"],\n'
        '  "editor_note": "一句话总结整片素材采购策略（例如先下哪2-3部高复用纪录片/采访就能覆盖全片70%空镜）",\n'
        '  "movies": [\n'
        "    {\n"
        '      "title": "《中文片名》(English Title)",\n'
        '      "subtitle": "年份 · 导演/类型（如 2014 · 科幻）",\n'
        '      "priority": "must",\n'
        '      "covered_timecodes": ["00:00:00", "00:03:20"],\n'
        '      "scenes_to_clip": "具体建议剪取的经典镜头描述",\n'
        '      "why": "一句话说明为什么高度贴合本片段落",\n'
        '      "search_query": "精准检索/下载关键词"\n'
        "    }\n"
        "  ],\n"
        '  "documentaries": [ ...同上结构... ],\n'
        '  "youtube_videos": [ ...同上结构，subtitle 写频道名与内容类型，search_query 写精准 YouTube/B站 搜索词... ],\n'
        '  "interviews_talks": [ ...同上结构，subtitle 写受访人物/平台/年份，search_query 写精准访谈/演讲搜索词... ]\n'
        "}"
    )
    return system_prompt, user_prompt


def _extract_json_object(raw_text: str) -> dict[str, Any]:
    text = (raw_text or "").strip()
    if text.startswith("```"):
        text = re.sub(r"^```(?:json)?\s*", "", text)
        text = re.sub(r"\s*```$", "", text)
    try:
        obj = json.loads(text)
        if isinstance(obj, dict):
            return obj
    except json.JSONDecodeError:
        pass
    start = text.find("{")
    end = text.rfind("}")
    if start >= 0 and end > start:
        obj = json.loads(text[start : end + 1])
        if isinstance(obj, dict):
            return obj
    raise ValueError("LLM did not return a valid JSON object")


def _call_gemini(system_prompt: str, user_prompt: str) -> tuple[dict[str, Any], str]:
    api_key = os.environ.get("GEMINI_API_KEY", "").strip()
    if not api_key:
        raise RuntimeError("GEMINI_API_KEY not configured")
    models = [os.environ.get("FILMCRAFT_SOURCE_PLAN_GEMINI_MODEL", "").strip() or "gemini-2.5-flash", "gemini-flash-latest"]
    last_err: Exception | None = None
    for model in models:
        url = f"https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent?key={api_key}"
        payload = {
            "systemInstruction": {"parts": [{"text": system_prompt}]},
            "contents": [{"role": "user", "parts": [{"text": user_prompt}]}],
            "generationConfig": {
                "temperature": 0.3,
                "responseMimeType": "application/json",
            },
        }
        req = Request(
            url,
            data=json.dumps(payload, ensure_ascii=False).encode("utf-8"),
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        try:
            with urlopen(req, timeout=60) as resp:
                body = json.loads(resp.read().decode("utf-8"))
            candidates = body.get("candidates") or []
            parts = ((candidates[0].get("content") or {}).get("parts") or []) if candidates else []
            text = "".join(str(p.get("text") or "") for p in parts if isinstance(p, dict))
            return _extract_json_object(text), f"gemini/{model}"
        except Exception as exc:
            last_err = exc
    raise RuntimeError(f"Gemini request failed: {last_err}")


def _call_openai(system_prompt: str, user_prompt: str) -> tuple[dict[str, Any], str]:
    api_key = os.environ.get("OPENAI_API_KEY", "").strip()
    if not api_key:
        raise RuntimeError("OPENAI_API_KEY not configured")
    override = os.environ.get("FILMCRAFT_SOURCE_PLAN_OPENAI_MODEL", "").strip()
    models = [override] if override else ["gpt-4.1-2025-04-14", "gpt-4o-mini"]
    last_err: Exception | None = None
    for model in models:
        payload = {
            "model": model,
            "temperature": 0.25,
            "response_format": {"type": "json_object"},
            "messages": [
                {"role": "system", "content": system_prompt},
                {"role": "user", "content": user_prompt},
            ],
        }
        req = Request(
            "https://api.openai.com/v1/chat/completions",
            data=json.dumps(payload, ensure_ascii=False).encode("utf-8"),
            headers={
                "Content-Type": "application/json",
                "Authorization": f"Bearer {api_key}",
            },
            method="POST",
        )
        try:
            with urlopen(req, timeout=60) as resp:
                body = json.loads(resp.read().decode("utf-8"))
            content = (((body.get("choices") or [{}])[0].get("message") or {}).get("content")) or ""
            return _extract_json_object(str(content)), f"openai/{model}"
        except Exception as exc:
            last_err = exc
    raise RuntimeError(f"OpenAI request failed: {last_err}")


def _call_llm_for_plan(system_prompt: str, user_prompt: str) -> tuple[dict[str, Any], str]:
    errors: list[str] = []
    for caller in (_call_openai, _call_gemini):
        try:
            return caller(system_prompt, user_prompt)
        except Exception as exc:
            errors.append(str(exc))
    raise gateway.Failure(
        f"生成整片推荐片单失败（请确认本机已配置 OPENAI_API_KEY 或 GEMINI_API_KEY 且网络可达）：{'; '.join(errors)[:220]}",
        502,
    )


def _normalize_items(raw_items: Any, category: str, local_films: list[str]) -> list[dict[str, Any]]:
    if not isinstance(raw_items, list):
        return []
    out: list[dict[str, Any]] = []
    seen: set[str] = set()
    for item in raw_items[:10]:
        if not isinstance(item, dict):
            continue
        title = str(item.get("title") or "").strip()
        if not title:
            continue
        norm_key = _normalize_match_text(title)
        if norm_key in seen:
            continue
        seen.add(norm_key)
        priority = str(item.get("priority") or "recommended").strip().lower()
        if priority not in {"must", "recommended"}:
            priority = "recommended"
        tcs_raw = item.get("covered_timecodes")
        tcs = [str(x).strip() for x in tcs_raw if str(x).strip()][:8] if isinstance(tcs_raw, list) else []
        search_query = str(item.get("search_query") or title).strip()
        matched = match_local_film(title, search_query, local_films)
        out.append({
            "category": category,
            "title": title,
            "subtitle": str(item.get("subtitle") or "").strip(),
            "priority": priority,
            "covered_timecodes": tcs,
            "scenes_to_clip": str(item.get("scenes_to_clip") or "").strip(),
            "why": str(item.get("why") or "").strip(),
            "search_query": search_query,
            "in_local_library": matched is not None,
            "matched_local_film": matched or "",
        })
    return out


def generate_source_plan(title: str, script_text: str, *, transcribed_srt: str = "") -> dict[str, Any]:
    """Generate a structured whole-project download source list and cache it for Markdown export."""
    cleaned_script = (script_text or "").strip()
    if not cleaned_script:
        raise gateway.Failure("缺少可分析的整片口播或字幕内容。", 400)

    lib = fetch_local_film_library()
    local_films: list[str] = lib["films"]
    system_prompt, user_prompt = _build_prompt(title or "FilmCraft 工程", cleaned_script, local_films)
    raw_plan, provider = _call_llm_for_plan(system_prompt, user_prompt)

    normalized: dict[str, list[dict[str, Any]]] = {}
    total = 0
    in_lib = 0
    for cat in CATEGORY_KEYS:
        items = _normalize_items(raw_plan.get(cat), cat, local_films)
        normalized[cat] = items
        total += len(items)
        in_lib += sum(1 for it in items if it["in_local_library"])

    themes_raw = raw_plan.get("core_themes")
    core_themes = [str(t).strip() for t in themes_raw if str(t).strip()][:8] if isinstance(themes_raw, list) else []
    plan_id = f"{datetime.now(timezone.utc).strftime('%Y%m%d-%H%M%S')}-{secrets.token_hex(3)}"

    doc: dict[str, Any] = {
        "plan_id": plan_id,
        "title": (title or "FilmCraft 工程").strip(),
        "provider": provider,
        "generated_at_utc": datetime.now(timezone.utc).isoformat(),
        "film_library_online": bool(lib["online"]),
        "film_library_url": lib["url"],
        "film_library_dir": lib["films_dir"],
        "film_library_count": int(lib["film_count"]),
        "core_themes": core_themes,
        "editor_note": str(raw_plan.get("editor_note") or "").strip(),
        "summary": {
            "total_recommended": total,
            "in_library_count": in_lib,
            "to_download_count": max(0, total - in_lib),
        },
        "movies": normalized["movies"],
        "documentaries": normalized["documentaries"],
        "youtube_videos": normalized["youtube_videos"],
        "interviews_talks": normalized["interviews_talks"],
        "transcribed_srt": transcribed_srt,
    }

    with _PLAN_LOCK:
        _CACHED_PLANS[plan_id] = doc
        while len(_CACHED_PLANS) > MAX_CACHED_PLANS:
            _CACHED_PLANS.popitem(last=False)

    return doc


def get_cached_plan(plan_id: str) -> dict[str, Any] | None:
    with _PLAN_LOCK:
        return _CACHED_PLANS.get(plan_id)


def render_source_plan_markdown(plan: dict[str, Any]) -> str:
    """Render a clean printable Markdown download shopping list for the editor."""
    s = plan.get("summary") or {}
    lines = [
        f"# 整片素材下载片单：{plan.get('title', 'FilmCraft 工程')}",
        "",
        f"- **总计推荐**：{s.get('total_recommended', 0)} 部（已在本地镜头库 {s.get('in_library_count', 0)} 部 · 待下载 {s.get('to_download_count', 0)} 部）",
        f"- **本地电影镜头库入库目录**：`{plan.get('film_library_dir', DEFAULT_FILM_LIBRARY_DIR)}`（下载放入后自动索引，访问 {plan.get('film_library_url', DEFAULT_FILM_LIBRARY_URL)} 搜索）",
    ]
    if plan.get("core_themes"):
        lines.append(f"- **核心视觉主题**：{' / '.join(plan['core_themes'])}")
    if plan.get("editor_note"):
        lines.append(f"- **采购策略建议**：{plan['editor_note']}")
    lines.append("")

    for cat in CATEGORY_KEYS:
        items = plan.get(cat) or []
        if not items:
            continue
        lines.append(f"## {CATEGORY_LABELS[cat]}（{len(items)}）")
        lines.append("")
        for it in items:
            status = "✅ 已在镜头库" if it.get("in_local_library") else "⬜ 待下载"
            prio = "【必下】" if it.get("priority") == "must" else "【推荐】"
            sub = f"（{it['subtitle']}）" if it.get("subtitle") else ""
            lines.append(f"- [ ] {status} {prio} **{it['title']}**{sub}")
            if it.get("scenes_to_clip"):
                lines.append(f"  - **建议剪取镜头**：{it['scenes_to_clip']}")
            if it.get("covered_timecodes"):
                lines.append(f"  - **覆盖时间码**：{', '.join(it['covered_timecodes'])}")
            if it.get("why"):
                lines.append(f"  - **推荐理由**：{it['why']}")
            if it.get("search_query"):
                lines.append(f"  - **检索词**：`{it['search_query']}`")
            if it.get("matched_local_film"):
                lines.append(f"  - **镜头库已命中**：`{it['matched_local_film']}`")
        lines.append("")

    return "\n".join(lines)
