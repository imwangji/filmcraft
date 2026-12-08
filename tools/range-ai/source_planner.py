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

CATEGORY_KEYS = ("youtube_videos", "documentaries", "movies", "public_materials", "broll_videos")
CATEGORY_LABELS = {
    "youtube_videos": "YouTube 视频",
    "documentaries": "纪录片",
    "movies": "电影",
    "public_materials": "公开资料",
    "broll_videos": "B-Roll 空镜",
}
PROJECT_ID_RE = re.compile(r"^[A-Za-z0-9_-]{3,80}$")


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


def _build_prompt(
    title: str,
    script_text: str,
    local_films: list[str],
    *,
    exclude_titles: list[str] | None = None,
    append_mode: bool = False,
    focus_category: str = "",
) -> tuple[str, str]:
    per_cat_target = "4~6" if focus_category else ("2~4" if append_mode else "3~5")
    focus_rule = ""
    if focus_category and focus_category in CATEGORY_LABELS:
        cat_label = CATEGORY_LABELS[focus_category]
        focus_rule = (
            f"\n6. 【定向追加要求】本次只需专注补充「{cat_label}（{focus_category}）」这一个分类，"
            f"生成 4~6 条全新、热门易下载的高质量推荐（其他 4 个分类数组请返回空数组 []）。\n"
        )
    system_prompt = (
        "你是顶级中文深度科普/商业/人物解读频道（如小Lin说、影视飓风、何同学、食贫道）的资深素材统筹与前期资料导演。"
        "剪辑师需要一份针对【整部影片】的「剪辑推荐片单」，按五大类精准列出最值得下载和取景的真实素材来源：\n"
        "1) youtube_videos（YouTube 科普/深度解析/实验/官方演示视频）\n"
        "2) documentaries（BBC / Netflix / NHK / PBS NOVA / 央视等真实纪录片与科普片）\n"
        "3) movies（真实院线电影或知名剧集，绝不能把纪录片放进 movies）\n"
        "4) public_materials（真实人物公开采访、TED/大学演讲、新闻发布会、播客对谈、公开文献与官方影像资料）\n"
        "5) broll_videos（高复用商业/免版权 B-Roll 空镜素材包或具体实拍场景，如航拍、显微延时、实验室操作、城市夜景、情绪氛围镜头）\n\n"
        "严格铁律：\n"
        "1. 前四类 100% 真实可查：必须是 IMDb / 豆瓣 / Netflix / BBC / NHK / PBS / YouTube / TED / 播客中真实存在的具体作品或真实采访！严禁编造像概括句一样的假片名！\n"
        "2. movies 和 documentaries 的 search_query 必须写成干净的「英文原名 + 年份」（如 `AlphaGo 2017`、`Her 2013`、`Human Nature 2019`），不要拼接 Netflix/PBS/documentary 等干扰词，确保磁力和 YouTube 都能一搜即中。\n"
        "3. broll_videos 必须给出具体的可检索空镜主题名称（如「实验室显微镜细胞分裂延时 4K」「霓虹都市深夜车流延时」「数据中心服务器机房推镜」），subtitle 写明建议景别/光线/素材站（如 Storyblocks / 4K 航拍），search_query 写精准英文空镜检索词。\n"
        "4. 每条必须写清楚【具体要剪什么画面】（scenes_to_clip）以及对应文稿的【时间码】（covered_timecodes，若输入含时间码请直接引用如 00:00:10）。\n"
        f"5. 每类精选 {per_cat_target} 条高复用优质推荐（宁缺毋滥）；覆盖核心段落的标 priority='must'，其余标 'recommended'。{focus_rule}"
        "必须严格输出合法 JSON 对象，不要包含 Markdown 代码块或任何额外解释文字。"
    )
    existing_note = (
        "用户本地电影镜头库中已入库的影片（若恰好高度匹配，可优先推荐并提醒可直接搜索）：\n"
        + "\n".join(f"- {f}" for f in local_films[:30])
        if local_films
        else "用户本地电影镜头库目前暂无相关成片。"
    )
    exclude_note = ""
    if exclude_titles:
        listed = "\n".join(f"- {t}" for t in exclude_titles[:80])
        exclude_note = (
            "\n\n【重要：本次为追加分析模式】\n"
            "以下片源/素材此前已经推荐过，【严禁重复或换个翻译重复出现】，必须挖掘全新的、不同角度、更丰富的补充片源：\n"
            f"{listed}\n"
        )
    condensed = condense_script_for_prompt(script_text)
    user_prompt = (
        f"工程标题：{title}\n\n"
        f"{existing_note}{exclude_note}\n\n"
        f"整片口播稿 / SRT 字幕如下：\n{condensed}\n\n"
        "请严格按以下 JSON 结构返回（5 个分类数组均需填写）：\n"
        "{\n"
        '  "core_themes": ["核心视觉主题1", "核心视觉主题2", "核心视觉主题3"],\n'
        '  "editor_note": "一句话总结整片素材采购与搭配策略",\n'
        '  "youtube_videos": [\n'
        "    {\n"
        '      "title": "具体视频标题或主题（含频道名）",\n'
        '      "subtitle": "频道名 · 内容类型（如 Kurzgesagt · 科普动画）",\n'
        '      "priority": "must",\n'
        '      "covered_timecodes": ["00:00:10", "00:03:20"],\n'
        '      "scenes_to_clip": "具体建议剪取的画面描述",\n'
        '      "why": "一句话说明为什么高度贴合本片段落",\n'
        '      "search_query": "精准检索关键词"\n'
        "    }\n"
        "  ],\n"
        '  "documentaries": [ ...同上结构，subtitle 写出品方·年份... ],\n'
        '  "movies": [ ...同上结构，subtitle 写年份·类型·导演... ],\n'
        '  "public_materials": [ ...同上结构，写真实访谈/演讲/新闻发布会/官方公开资料，subtitle 写人物·平台·年份... ],\n'
        '  "broll_videos": [ ...同上结构，写可直接搜索下载的高清 B-Roll 空镜主题，subtitle 写景别/风格/素材库建议... ]\n'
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


def _normalize_items(raw_items: Any, category: str, local_films: list[str], *, round_num: int = 1) -> list[dict[str, Any]]:
    if not isinstance(raw_items, list):
        return []
    out: list[dict[str, Any]] = []
    seen: set[str] = set()
    for item in raw_items[:16]:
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
        item_round = int(item.get("round") or round_num)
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
            "round": item_round,
        })
    return out


def _project_cache_file(projects_dir: Path | None, project_id: str) -> Path | None:
    pid = (project_id or "").strip()
    if projects_dir is None or not pid or not PROJECT_ID_RE.fullmatch(pid):
        return None
    root = projects_dir.resolve()
    proj_dir = (root / pid).resolve()
    try:
        proj_dir.relative_to(root)
    except ValueError:
        return None
    if not proj_dir.is_dir():
        return None
    return proj_dir / "source_plan.json"


def _refresh_plan_library_matches(doc: dict[str, Any], lib: dict[str, Any]) -> dict[str, Any]:
    local_films: list[str] = lib["films"]
    total = 0
    in_lib = 0
    # Upgrade legacy `interviews_talks` into `public_materials` seamlessly.
    if not doc.get("public_materials") and doc.get("interviews_talks"):
        doc["public_materials"] = doc["interviews_talks"]
    for cat in CATEGORY_KEYS:
        items = doc.get(cat) or []
        if not isinstance(items, list):
            items = []
        for it in items:
            if not isinstance(it, dict):
                continue
            matched = match_local_film(str(it.get("title") or ""), str(it.get("search_query") or ""), local_films)
            if matched is not None:
                it["in_local_library"] = True
                it["matched_local_film"] = matched
            else:
                prev_rel = str(it.get("matched_local_film") or "").strip()
                films_root = Path(lib["films_dir"])
                still_on_disk = bool(prev_rel) and (films_root / prev_rel).is_file()
                it["in_local_library"] = still_on_disk
                if not still_on_disk:
                    it["matched_local_film"] = ""
            it.setdefault("round", 1)
        doc[cat] = items
        total += len(items)
        in_lib += sum(1 for it in items if isinstance(it, dict) and it.get("in_local_library"))
    doc["interviews_talks"] = doc.get("public_materials") or []
    doc["film_library_online"] = bool(lib["online"])
    doc["film_library_url"] = lib["url"]
    doc["film_library_dir"] = lib["films_dir"]
    doc["film_library_count"] = int(lib["film_count"])
    doc["summary"] = {
        "total_recommended": total,
        "in_library_count": in_lib,
        "to_download_count": max(0, total - in_lib),
    }
    doc.setdefault("analysis_rounds", 1)
    return doc


def load_project_source_plan(projects_dir: Path | None, project_id: str) -> dict[str, Any] | None:
    """Load persisted project source plan JSON if it exists and refresh local library match flags."""
    cache_path = _project_cache_file(projects_dir, project_id)
    if cache_path is None or not cache_path.is_file():
        return None
    try:
        doc = json.loads(cache_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return None
    if not isinstance(doc, dict):
        return None
    lib = fetch_local_film_library()
    doc = _refresh_plan_library_matches(doc, lib)
    doc["project_id"] = project_id
    pid = str(doc.get("plan_id") or "").strip()
    if pid:
        with _PLAN_LOCK:
            _CACHED_PLANS[pid] = doc
    return doc


def save_project_source_plan(projects_dir: Path | None, project_id: str, doc: dict[str, Any]) -> None:
    cache_path = _project_cache_file(projects_dir, project_id)
    if cache_path is None:
        return
    tmp = cache_path.with_suffix(".json.tmp")
    tmp.write_text(json.dumps(doc, ensure_ascii=False, indent=2), encoding="utf-8")
    os.replace(tmp, cache_path)


def _extract_category_raw(raw_plan: dict[str, Any], cat: str) -> Any:
    if cat == "public_materials":
        return raw_plan.get("public_materials") or raw_plan.get("interviews_talks")
    if cat == "broll_videos":
        return raw_plan.get("broll_videos") or raw_plan.get("stock_videos") or raw_plan.get("block_videos")
    return raw_plan.get(cat)


def generate_source_plan(
    title: str,
    script_text: str,
    *,
    transcribed_srt: str = "",
    project_id: str = "",
    projects_dir: Path | None = None,
    mode: str = "fresh",
    focus_category: str = "",
) -> dict[str, Any]:
    """Generate (or append to) a structured whole-project recommendation list and persist per project."""
    cleaned_script = (script_text or "").strip()
    if not cleaned_script:
        raise gateway.Failure("缺少可分析的整片口播或字幕内容。", 400)

    append_mode = (mode or "fresh").strip().lower() == "append"
    clean_focus = (focus_category or "").strip().lower()
    if clean_focus not in CATEGORY_KEYS:
        clean_focus = ""
    existing_doc = load_project_source_plan(projects_dir, project_id) if (append_mode and project_id) else None
    if not existing_doc:
        append_mode = False
        clean_focus = ""

    exclude_titles: list[str] = []
    if existing_doc:
        cats_to_list = (clean_focus,) if clean_focus else CATEGORY_KEYS
        for cat in cats_to_list:
            for item in existing_doc.get(cat) or []:
                if isinstance(item, dict) and item.get("title"):
                    exclude_titles.append(str(item["title"]))

    lib = fetch_local_film_library()
    local_films: list[str] = lib["films"]
    system_prompt, user_prompt = _build_prompt(
        title or "FilmCraft 工程",
        cleaned_script,
        local_films,
        exclude_titles=exclude_titles,
        append_mode=append_mode,
        focus_category=clean_focus,
    )
    raw_plan, provider = _call_llm_for_plan(system_prompt, user_prompt)

    next_round = int(existing_doc.get("analysis_rounds") or 1) + 1 if existing_doc else 1
    normalized: dict[str, list[dict[str, Any]]] = {}
    for cat in CATEGORY_KEYS:
        if existing_doc and clean_focus and cat != clean_focus:
            normalized[cat] = list(existing_doc.get(cat) or [])
            continue
        new_items = _normalize_items(_extract_category_raw(raw_plan, cat), cat, local_films, round_num=next_round)
        if existing_doc:
            base_items = list(existing_doc.get(cat) or [])
            seen_keys = {_normalize_match_text(str(it.get("title") or "")) for it in base_items if isinstance(it, dict)}
            for it in new_items:
                key = _normalize_match_text(it["title"])
                if key and key not in seen_keys:
                    seen_keys.add(key)
                    base_items.append(it)
            normalized[cat] = base_items
        else:
            normalized[cat] = new_items

    themes_raw = raw_plan.get("core_themes")
    new_themes = [str(t).strip() for t in themes_raw if str(t).strip()][:8] if isinstance(themes_raw, list) else []
    if existing_doc:
        merged_themes = list(existing_doc.get("core_themes") or [])
        for theme in new_themes:
            if theme not in merged_themes and len(merged_themes) < 10:
                merged_themes.append(theme)
        core_themes = merged_themes
    else:
        core_themes = new_themes

    plan_id = f"{datetime.now(timezone.utc).strftime('%Y%m%d-%H%M%S')}-{secrets.token_hex(3)}"
    kept_srt = transcribed_srt or (str(existing_doc.get("transcribed_srt") or "") if existing_doc else "")
    editor_note = str(raw_plan.get("editor_note") or "").strip()
    if not editor_note and existing_doc:
        editor_note = str(existing_doc.get("editor_note") or "").strip()

    doc: dict[str, Any] = {
        "plan_id": plan_id,
        "project_id": project_id,
        "analysis_rounds": next_round,
        "title": (title or "FilmCraft 工程").strip(),
        "provider": provider,
        "generated_at_utc": datetime.now(timezone.utc).isoformat(),
        "core_themes": core_themes,
        "editor_note": editor_note,
        "youtube_videos": normalized["youtube_videos"],
        "documentaries": normalized["documentaries"],
        "movies": normalized["movies"],
        "public_materials": normalized["public_materials"],
        "broll_videos": normalized["broll_videos"],
        "interviews_talks": normalized["public_materials"],
        "transcribed_srt": kept_srt,
    }
    doc = _refresh_plan_library_matches(doc, lib)

    with _PLAN_LOCK:
        _CACHED_PLANS[plan_id] = doc
        while len(_CACHED_PLANS) > MAX_CACHED_PLANS:
            _CACHED_PLANS.popitem(last=False)

    if project_id:
        save_project_source_plan(projects_dir, project_id, doc)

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
