"""Multi-clip editing asset recommender and local FilmLibrary shot searcher.

Given one or more selected timeline clip fragments (each with either existing
caption/transcript text or server-side file timestamps), transcribes any
uncaptioned clips, generates targeted Chinese visual queries per clip, and
searches the local FilmLibrary (`http://127.0.0.1:8765/api/search`) for every
selected clip fragment.
"""

from __future__ import annotations

import json
import re
from typing import Any
from urllib.parse import urlencode
from urllib.request import ProxyHandler, build_opener

import gateway
import range_transcribe
import source_planner
import storage

MAX_CLIPS_PER_SEARCH = 24
SRT_INDEX_RE = re.compile(r"^\d+$")
SRT_TIME_RE = re.compile(r"^\d{2}:\d{2}:\d{2}[,.]\d{3}\s*-->\s*\d{2}:\d{2}:\d{2}[,.]\d{3}")


def strip_srt_to_plain(raw_text: str) -> str:
    """Convert SRT subtitle text or plain dialogue into clean single-paragraph speech text."""
    lines: list[str] = []
    for raw_line in (raw_text or "").replace("\r\n", "\n").splitlines():
        line = raw_line.strip()
        if not line or SRT_INDEX_RE.fullmatch(line) or SRT_TIME_RE.match(line):
            continue
        lines.append(line)
    return " ".join(lines).strip()


def format_sec_tc(sec: float) -> str:
    total = max(0, int(round(float(sec))))
    hours, rem = divmod(total, 3600)
    minutes, seconds = divmod(rem, 60)
    if hours > 0:
        return f"{hours:02d}:{minutes:02d}:{seconds:02d}"
    return f"{minutes:02d}:{seconds:02d}"


def _fallback_queries_for_clip(label: str, spoken_text: str) -> dict[str, Any]:
    """Deterministic local fallback when no external LLM API key is configured or reachable."""
    cleaned = re.sub(r"[\s，。！？、；：,.!?;:\"'“”‘’()（）\[\]【】]+", " ", spoken_text or "").strip()
    tokens = [tok for tok in cleaned.split() if len(tok) >= 2]
    stem = re.sub(r"\.[A-Za-z0-9]{2,5}$", "", (label or "").strip())

    queries: list[str] = []
    if cleaned:
        # Take concise 6-14 char chunks from the spoken text for BGE semantic search.
        snippet = cleaned[:28].strip()
        if snippet:
            queries.append(snippet)
        if len(cleaned) > 28:
            mid = cleaned[28:56].strip()
            if mid and mid not in queries:
                queries.append(mid)
    if not queries and stem:
        queries.append(stem)
    if not queries:
        queries.append("空镜 特写 氛围画面")

    topic = (spoken_text[:18] + ("…" if len(spoken_text) > 18 else "")) if spoken_text else (stem or "当前片段")
    ext_query = " ".join(tokens[:4]) if tokens else (stem or "cinematic b-roll")
    return {
        "topic": topic,
        "visual_direction": "根据片段语义优先搭配相关场景空镜、动作特写或资料画面。",
        "library_queries": queries[:3],
        "external_queries": [ext_query],
    }


def _plan_queries_with_llm(title: str, clip_inputs: list[dict[str, Any]]) -> tuple[dict[int, dict[str, Any]], str]:
    """Generate per-clip visual search queries in a single batched LLM call, with local fallback."""
    system_prompt = (
        "你是顶级中文深度科普/商业/人物频道（如小Lin说、影视飓风、何同学）的资深剪辑素材统筹。\n"
        "剪辑师在时间线上选中了 1 个或多个视频片段，请你针对【每一个选中片段】分别给出可直接用于搜索"
        "本地中文电影镜头库（BGE 语义检索，库内为电影/纪录片/访谈的中文画面描述与对白）的检索词。\n\n"
        "严格要求：\n"
        "1. 必须覆盖输入的每一个 clip_index，不能漏掉任何一个片段。\n"
        "2. 每个片段提供 2～3 条 `library_queries`：必须是简短具体的简体中文画面或概念短语（6～16字），"
        "优先「主体 + 场景/动作/氛围」（如「实验室 显微镜 细胞」「夜晚城市 车流 延时」「办公室 敲键盘 特写」"
        "或访谈关键词），不要写抽象长句，不要带书名号。\n"
        "3. 每个片段提供 1～2 条 `external_queries`：适合在 YouTube / B站补充搜索下载的英文或双语关键词。\n"
        "4. 只输出严格 JSON 对象，结构如下：\n"
        '{"clips":[{"clip_index":1,"topic":"4-14字主题","visual_direction":"15-40字配镜思路",'
        '"library_queries":["中文镜头搜词1","中文镜头搜词2"],"external_queries":["English or bilingual query"]}]}'
    )
    compact_clips = [
        {
            "clip_index": item["clip_index"],
            "label": item["label"],
            "timecode": f"{item['start_tc']} - {item['end_tc']}",
            "spoken_text": item["spoken_text"][:600] or "(未检测到人声口播，请根据片段名与工程主题推荐适配空镜)",
        }
        for item in clip_inputs
    ]
    user_prompt = (
        f"工程名称：{title}\n"
        f"共选中 {len(compact_clips)} 个时间线片段，请逐一生成剪辑素材检索方案：\n"
        f"{json.dumps(compact_clips, ensure_ascii=False, indent=2)}"
    )

    parsed: dict[str, Any] | None = None
    provider = "local-fallback"
    for caller in (source_planner._call_openai, source_planner._call_gemini):
        try:
            parsed, provider = caller(system_prompt, user_prompt)
            break
        except Exception:
            continue

    by_index: dict[int, dict[str, Any]] = {}
    if isinstance(parsed, dict) and isinstance(parsed.get("clips"), list):
        for entry in parsed["clips"]:
            if not isinstance(entry, dict):
                continue
            try:
                idx = int(entry.get("clip_index"))
            except (TypeError, ValueError):
                continue
            lib_q = [str(q).strip() for q in (entry.get("library_queries") or []) if str(q).strip()][:3]
            ext_q = [str(q).strip() for q in (entry.get("external_queries") or []) if str(q).strip()][:2]
            by_index[idx] = {
                "topic": str(entry.get("topic") or "").strip()[:48],
                "visual_direction": str(entry.get("visual_direction") or "").strip()[:140],
                "library_queries": lib_q,
                "external_queries": ext_q,
            }

    # Ensure every selected clip has valid queries even if LLM omitted one or failed.
    for item in clip_inputs:
        idx = item["clip_index"]
        fallback = _fallback_queries_for_clip(item["label"], item["spoken_text"])
        current = by_index.get(idx)
        if not current:
            by_index[idx] = fallback
        else:
            if not current["topic"]:
                current["topic"] = fallback["topic"]
            if not current["visual_direction"]:
                current["visual_direction"] = fallback["visual_direction"]
            if not current["library_queries"]:
                current["library_queries"] = fallback["library_queries"]
            if not current["external_queries"]:
                current["external_queries"] = fallback["external_queries"]

    return by_index, provider


def search_film_library_shots(base_url: str, query: str, limit: int = 5) -> list[dict[str, Any]]:
    """Query local FilmLibrary `GET /api/search` directly over loopback without proxy."""
    q = (query or "").strip()
    if not q:
        return []
    opener = build_opener(ProxyHandler({}), gateway.NoRedirect())
    qs = urlencode({"q": q, "limit": max(1, min(12, int(limit)))})
    try:
        with opener.open(f"{base_url}/api/search?{qs}", timeout=6) as resp:
            if resp.status != 200:
                return []
            data = json.loads(resp.read().decode("utf-8"))
        shots = data.get("shots")
        return shots if isinstance(shots, list) else []
    except Exception:
        return []


def _format_shot_hit(shot: dict[str, Any], matched_query: str) -> dict[str, Any]:
    start_s = float(shot.get("start") or 0.0)
    end_s = float(shot.get("end") or start_s)
    dur_s = float(shot.get("duration") or max(0.0, end_s - start_s))
    score_val = shot.get("score")
    score = round(float(score_val), 3) if isinstance(score_val, (int, float)) else 0.0
    tags = [str(t).strip() for t in (shot.get("tags") or []) if str(t).strip()][:6]
    return {
        "shot_id": str(shot.get("id") or ""),
        "film": str(shot.get("film") or ""),
        "start_sec": round(start_s, 3),
        "end_sec": round(end_s, 3),
        "duration_sec": round(dur_s, 2),
        "timecode": f"{format_sec_tc(start_s)} – {format_sec_tc(end_s)}",
        "description": str(shot.get("description") or "").strip(),
        "dialogue": str(shot.get("dialogue") or "").strip(),
        "tags": tags,
        "score": score,
        "matched_query": matched_query,
        "clip_url": str(shot.get("clip_url") or ""),
        "download_url": str(shot.get("download_url") or ""),
        "thumbnail_url": str(shot.get("thumbnail_url") or ""),
    }


def search_assets_for_clips(
    store: storage.Storage,
    title: str,
    raw_clips: list[dict[str, Any]],
    shots_per_clip: int = 5,
) -> dict[str, Any]:
    if not isinstance(raw_clips, list) or not raw_clips:
        raise gateway.Failure("请先在时间线上选中至少一个片段。", 400)
    if len(raw_clips) > MAX_CLIPS_PER_SEARCH:
        raise gateway.Failure(f"单次最多同时搜索 {MAX_CLIPS_PER_SEARCH} 个选中片段。", 400)

    prepared: list[dict[str, Any]] = []
    for pos, raw in enumerate(raw_clips, 1):
        if not isinstance(raw, dict):
            continue
        clip_index = int(raw.get("clip_index") or pos)
        label = str(raw.get("label") or f"片段 {pos}").strip()[:120]
        start_ms = max(0, int(raw.get("start_ms") or 0))
        end_ms = max(start_ms, int(raw.get("end_ms") or start_ms))
        start_tc = str(raw.get("start_tc") or format_sec_tc(start_ms / 1000.0)).strip()
        end_tc = str(raw.get("end_tc") or format_sec_tc(end_ms / 1000.0)).strip()
        raw_text = str(raw.get("text") or "").strip()
        spoken = strip_srt_to_plain(raw_text) if raw_text else ""

        if not spoken:
            segments = raw.get("segments")
            if isinstance(segments, list) and segments:
                try:
                    srt_text = range_transcribe.transcribe_range(store, segments, start_ms, end_ms)
                    spoken = strip_srt_to_plain(srt_text)
                except gateway.Failure:
                    spoken = ""
                except Exception:
                    spoken = ""

        prepared.append({
            "clip_index": clip_index,
            "label": label,
            "start_ms": start_ms,
            "end_ms": end_ms,
            "start_tc": start_tc,
            "end_tc": end_tc,
            "spoken_text": spoken,
        })

    if not prepared:
        raise gateway.Failure("未找到有效的选中片段信息。", 400)

    planned_by_idx, provider = _plan_queries_with_llm(title or "FilmCraft 工程", prepared)
    lib_info = source_planner.fetch_local_film_library()
    lib_online = bool(lib_info.get("online"))
    lib_url = str(lib_info.get("url") or source_planner.DEFAULT_FILM_LIBRARY_URL)
    lib_count = int(lib_info.get("film_count") or 0)

    per_clip_limit = max(1, min(10, int(shots_per_clip or 5)))
    clip_results: list[dict[str, Any]] = []
    total_shots = 0

    for item in prepared:
        idx = item["clip_index"]
        plan = planned_by_idx[idx]
        lib_queries = plan["library_queries"]
        ext_queries = plan["external_queries"]

        merged_shots: dict[str, dict[str, Any]] = {}
        if lib_online:
            for q in lib_queries:
                raw_hits = search_film_library_shots(lib_url, q, limit=per_clip_limit)
                for raw_shot in raw_hits:
                    if not isinstance(raw_shot, dict):
                        continue
                    sid = str(raw_shot.get("id") or "").strip()
                    if not sid:
                        continue
                    hit = _format_shot_hit(raw_shot, q)
                    prev = merged_shots.get(sid)
                    if prev is None or hit["score"] > prev["score"]:
                        merged_shots[sid] = hit

        ranked_shots = sorted(merged_shots.values(), key=lambda s: s["score"], reverse=True)[:per_clip_limit]
        total_shots += len(ranked_shots)
        clip_results.append({
            "clip_index": idx,
            "label": item["label"],
            "start_ms": item["start_ms"],
            "end_ms": item["end_ms"],
            "start_tc": item["start_tc"],
            "end_tc": item["end_tc"],
            "spoken_text": item["spoken_text"],
            "topic": plan["topic"],
            "visual_direction": plan["visual_direction"],
            "library_queries": lib_queries,
            "external_queries": ext_queries,
            "shots": ranked_shots,
        })

    return {
        "title": title or "FilmCraft 工程",
        "provider": provider,
        "film_library_online": lib_online,
        "film_library_url": lib_url,
        "film_library_count": lib_count,
        "total_clips": len(clip_results),
        "total_shots": total_shots,
        "clips": clip_results,
    }
