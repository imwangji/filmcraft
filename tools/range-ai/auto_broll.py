"""One-click I/O Auto-Populate Visuals (V2) planner (MAJI-52).

Given a timeline In/Out range `[start_ms, end_ms]`, plans well-paced visual cutaway beats
from captions / GPU Whisper transcription / existing AI editing advice, matches each beat
jointly across:
  1. Active project's already-imported `AI 素材` (movies, documentaries, YouTube, public materials
     in `source_plan.json`, using `covered_timecodes` + `highlight_cues` / `clip_locator`), and
  2. Local `Z:\\FilmLibrary` (`127.0.0.1:8765`) visual semantic shot library (with 0.5s
     server-local MP4 shot ingestion via `media_integrations.ingest_library_shot`).

Returns non-overlapping, deduplicated V2 placement descriptors ready to be committed on the
timeline in a single `Ctrl+Z` undoable edit group.
"""

from __future__ import annotations

import json
import re
from typing import Any

import clip_asset_search
import clip_locator
import gateway
import media_integrations
import project_media_ingest
import range_transcribe
import source_planner
import storage as storage_mod


MAX_BEATS_PER_IO = 48
VISUAL_TECHNIQUES = frozenset(
    {"b_roll", "movie_clip", "visual_card", "archive_footage", "documentary_clip", "montage", "overlay", "cutaway"}
)


def _parse_tc_sec(tc: str) -> float | None:
    raw = (tc or "").strip().split("-", 1)[0].split("–", 1)[0].strip()
    parts = raw.split(":")
    try:
        if len(parts) == 3:
            return int(parts[0]) * 3600 + int(parts[1]) * 60 + float(parts[2].replace(",", "."))
        if len(parts) == 2:
            return int(parts[0]) * 60 + float(parts[1].replace(",", "."))
    except ValueError:
        return None
    return None


def _extract_tokens(text: str) -> set[str]:
    low = (text or "").lower()
    ascii_toks = {t for t in re.findall(r"[a-z0-9]{2,}", low) if t not in {"the", "and", "for", "with", "that", "this"}}
    # Extract 2-char Chinese bigrams for lightweight semantic overlap without external deps
    zh_runs = re.findall(r"[\u4e00-\u9fff]{2,}", low)
    zh_toks: set[str] = set()
    for run in zh_runs:
        if len(run) <= 4:
            zh_toks.add(run)
        for i in range(len(run) - 1):
            zh_toks.add(run[i : i + 2])
    return ascii_toks | zh_toks


def _overlaps_occupied(start: float, end: float, occupied: list[tuple[float, float]], margin: float = 1.2) -> bool:
    for os_s, oe_s in occupied:
        if start < (oe_s + margin) and end > (os_s - margin):
            return True
    return False


def _build_visual_beats(
    *,
    start_sec: float,
    end_sec: float,
    srt_text: str,
    advice_sentences: list[dict[str, Any]],
    max_beats: int,
    occupied_v2: list[tuple[float, float]] | None = None,
) -> list[dict[str, Any]]:
    """Select well-paced, non-overlapping visual cutaway beats inside `[start_sec, end_sec]`."""
    span = max(0.0, end_sec - start_sec)
    if span < 2.0:
        return []
    occupied = occupied_v2 or []
    auto_target = max(2, min(MAX_BEATS_PER_IO, int(round(span / 11.0))))
    max_beats = max(1, min(int(max_beats or auto_target), MAX_BEATS_PER_IO))

    candidates: list[dict[str, Any]] = []

    # Priority 1: Use existing `分析 I/O` advice sentences when provided
    for s in advice_sentences or []:
        if not isinstance(s, dict):
            continue
        s_start = float(s.get("start_ms") or 0) / 1000.0
        s_end = float(s.get("end_ms") or 0) / 1000.0
        if s_end <= start_sec or s_start >= end_sec:
            continue
        tech = str(s.get("primary_technique") or "").lower()
        needs = bool(s.get("needs_action", True))
        if not needs and tech not in VISUAL_TECHNIQUES:
            continue
        if tech == "host_punch_in":
            continue
        terms = [str(t).strip() for t in (s.get("asset_search_terms") or []) if str(t).strip()]
        kws = [str(k).strip() for k in (s.get("highlight_keywords") or []) if str(k).strip()]
        spoken = str(s.get("text") or "").strip()
        action = str(s.get("editor_action") or "").strip()
        clamped_s = max(start_sec, s_start)
        dur = min(6.0, max(3.2, min(end_sec, s_end) - clamped_s))
        if clamped_s + dur > end_sec:
            dur = max(2.2, end_sec - clamped_s)
        candidates.append(
            {
                "timeline_start_sec": round(clamped_s, 3),
                "duration_sec": round(dur, 3),
                "spoken_text": spoken or action,
                "hint_query": " ".join(terms[:2]) or " ".join(kws[:3]) or action[:32],
                "priority": 3 if tech in VISUAL_TECHNIQUES else 2,
            }
        )

    # Priority 2: Build beats from SRT subtitle blocks
    if not candidates and (srt_text or "").strip():
        blocks = project_media_ingest.parse_subtitle_blocks(srt_text)
        in_range = [
            b
            for b in blocks
            if float(b.get("end_sec") or 0.0) > start_sec and float(b.get("start_sec") or 0.0) < end_sec
        ]
        # Group into ~4-6s spoken clusters spaced across the I/O range
        stride = max(6.0, max(0.0, span - 4.0) / max(1, min(max_beats, max(2, int(span // 8.0)))))
        next_allowed = start_sec + min(1.5, span * 0.1)
        idx = 0
        while idx < len(in_range) and len(candidates) < max_beats:
            blk = in_range[idx]
            b_start = max(start_sec, float(blk["start_sec"]))
            if b_start < next_allowed:
                idx += 1
                continue
            # Gather 1-2 blocks of text for richer visual query context
            texts = [str(blk.get("text") or "").strip()]
            b_end = min(end_sec, float(blk["end_sec"]))
            j = idx + 1
            while j < len(in_range) and (b_end - b_start) < 4.5 and len(texts) < 3:
                nxt = in_range[j]
                if float(nxt["start_sec"]) - b_end > 2.5:
                    break
                texts.append(str(nxt.get("text") or "").strip())
                b_end = min(end_sec, float(nxt["end_sec"]))
                j += 1
            dur = min(6.0, max(3.5, b_end - b_start))
            if b_start + dur > end_sec:
                dur = max(2.4, end_sec - b_start)
            if dur >= 2.2:
                candidates.append(
                    {
                        "timeline_start_sec": round(b_start, 3),
                        "duration_sec": round(dur, 3),
                        "spoken_text": " ".join(t for t in texts if t),
                        "hint_query": "",
                        "priority": 2,
                    }
                )
                next_allowed = b_start + max(dur + 2.0, stride)
            idx = max(idx + 1, j)

    # Priority 3: Evenly spaced silent/music B-roll beats fallback
    if not candidates:
        count = max(1, min(max_beats, max(1, int(span // 8.0))))
        step = span / count
        for i in range(count):
            s = start_sec + i * step + min(0.8, step * 0.1)
            dur = min(5.0, max(2.8, step * 0.65))
            if s + dur > end_sec:
                dur = max(2.0, end_sec - s)
            if dur >= 2.0:
                candidates.append(
                    {
                        "timeline_start_sec": round(s, 3),
                        "duration_sec": round(dur, 3),
                        "spoken_text": "",
                        "hint_query": "",
                        "priority": 1,
                    }
                )

    # Enforce strict non-overlap with >= 1.5s natural breathing gap AND skip existing V2 clips
    candidates.sort(key=lambda c: c["timeline_start_sec"])
    paced: list[dict[str, Any]] = []
    last_end = -1e9
    for c in candidates:
        c_start = c["timeline_start_sec"]
        c_end = c_start + c["duration_sec"]
        if c_start < last_end + 1.5:
            continue
        if _overlaps_occupied(c_start, c_end, occupied):
            continue
        paced.append(c)
        last_end = c_end
        if len(paced) >= max_beats:
            break
    return paced


def _generate_beat_queries(title: str, beats: list[dict[str, Any]]) -> list[str]:
    """Generate concise Chinese visual search phrases for every beat in one batched LLM call (with fallback)."""
    if not beats:
        return []
    clip_inputs = []
    for i, b in enumerate(beats, 1):
        clip_inputs.append(
            {
                "clip_index": i,
                "label": b.get("hint_query") or title or f"镜头 {i}",
                "start_tc": clip_asset_search.format_sec_tc(b["timeline_start_sec"]),
                "end_tc": clip_asset_search.format_sec_tc(b["timeline_start_sec"] + b["duration_sec"]),
                "spoken_text": b.get("spoken_text") or b.get("hint_query") or title,
            }
        )
    by_idx, _ = clip_asset_search._plan_queries_with_llm(title or "MAJI TV 视频", clip_inputs)
    queries: list[str] = []
    for i, b in enumerate(beats, 1):
        hint = (b.get("hint_query") or "").strip()
        entry = by_idx.get(i) or {}
        lib_qs = entry.get("library_queries") or []
        q = (lib_qs[0] if lib_qs else "") or hint or (b.get("spoken_text") or "")[:24].strip() or title or "科技 城市 空镜"
        queries.append(q)
    return queries


def _load_imported_project_assets(store: storage_mod.Storage, project_id: str) -> list[dict[str, Any]]:
    """Collect all imported media cards from `<project_id>/source_plan.json` whose files exist in Storage."""
    if not project_id:
        return []
    doc = source_planner.load_project_source_plan(store.projects_root, project_id)
    if not isinstance(doc, dict):
        return []
    assets: list[dict[str, Any]] = []
    for cat_key in ("movies", "documentaries", "youtube_videos", "public_materials"):
        items = doc.get(cat_key) or []
        if not isinstance(items, list):
            continue
        for idx, item in enumerate(items):
            if not isinstance(item, dict):
                continue
            fid = str(item.get("imported_file_id") or "").strip()
            vpath = str(item.get("imported_virtual_path") or "").strip()
            furl = str(item.get("imported_file_url") or "").strip()
            fbytes = int(item.get("imported_bytes") or 0)
            if not (fid and vpath and furl and fbytes > 0):
                continue
            try:
                store.resolve_file(fid)
            except Exception:
                continue
            cov_secs = [sec for tc in (item.get("covered_timecodes") or []) if (sec := _parse_tc_sec(str(tc))) is not None]
            cues = [c for c in (item.get("highlight_cues") or []) if isinstance(c, dict)]
            assets.append(
                {
                    "card_key": f"{cat_key}:{idx}",
                    "category": cat_key,
                    "file_id": fid,
                    "title": str(item.get("title") or item.get("imported_name") or "").strip(),
                    "scenes_to_clip": str(item.get("scenes_to_clip") or "").strip(),
                    "why": str(item.get("why") or "").strip(),
                    "covered_secs": cov_secs,
                    "tokens": _extract_tokens(f"{item.get('title', '')} {item.get('scenes_to_clip', '')} {item.get('why', '')}"),
                    "cues": cues,
                    "virtual_path": vpath,
                    "file_url": furl,
                    "bytes": fbytes,
                    "proxy_path": str(item.get("imported_proxy_path") or ""),
                    "proxy_url": str(item.get("imported_proxy_url") or ""),
                    "proxy_bytes": int(item.get("imported_proxy_bytes") or 0),
                }
            )
    return assets


def _ensure_asset_cues(store: storage_mod.Storage, project_id: str, asset: dict[str, Any]) -> list[dict[str, Any]]:
    if asset["cues"]:
        return asset["cues"]
    try:
        res = clip_locator.locate_highlight_cues(
            store,
            project_id=project_id,
            card_key=asset["card_key"],
            file_id=asset["file_id"],
            title=asset["title"],
            scenes_to_clip=asset["scenes_to_clip"],
            why=asset["why"],
            max_cues=5,
        )
        asset["cues"] = res.get("highlight_cues") or []
    except Exception:
        asset["cues"] = [{"start_sec": 15.0, "end_sec": 22.0, "timecode": "00:15", "label": asset["title"][:32]}]
    return asset["cues"]


def plan_auto_broll_for_io(
    store: storage_mod.Storage,
    *,
    project_id: str = "",
    title: str = "",
    start_ms: int,
    end_ms: int,
    srt: str = "",
    segments: list[dict[str, Any]] | None = None,
    advice_sentences: list[dict[str, Any]] | None = None,
    occupied_v2: list[Any] | None = None,
    max_beats: int = 0,
) -> dict[str, Any]:
    """Plan and stage ready-to-place V2 visual cutaways for `[start_ms, end_ms]`."""
    start_ms = max(0, int(start_ms or 0))
    end_ms = max(start_ms, int(end_ms or start_ms))
    if end_ms - start_ms < 2000:
        raise gateway.Failure("请先在时间轴上标记至少 2 秒的 I/O 区间。", 400)

    start_sec = start_ms / 1000.0
    end_sec = end_ms / 1000.0
    parsed_occupied: list[tuple[float, float]] = []
    for pair in occupied_v2 or []:
        if isinstance(pair, (list, tuple)) and len(pair) >= 2:
            try:
                s_val, e_val = float(pair[0]), float(pair[1])
                if e_val > s_val:
                    parsed_occupied.append((s_val, e_val))
            except (TypeError, ValueError):
                continue

    # 1. Obtain timed SRT for the I/O range (transcribe on GPU if no captions exist)
    srt_text = (srt or "").strip()
    if not srt_text and not advice_sentences and segments:
        try:
            srt_text = range_transcribe.transcribe_range(store, segments, start_ms, end_ms)
        except Exception:
            srt_text = ""

    # 2. Build paced visual beats across `[start_sec, end_sec]` avoiding already-occupied V2 clips
    beats = _build_visual_beats(
        start_sec=start_sec,
        end_sec=end_sec,
        srt_text=srt_text,
        advice_sentences=advice_sentences or [],
        max_beats=max_beats,
        occupied_v2=parsed_occupied,
    )
    if not beats:
        raise gateway.Failure("当前 I/O 区间内没有可新铺画面的空位（V2 可能已铺满）。", 400)

    # 3. Generate concise Chinese visual search queries per beat
    beat_queries = _generate_beat_queries(title, beats)

    # 4. Load both asset pools: active project `AI 素材` + local `Z:\FilmLibrary` (8765)
    project_assets = _load_imported_project_assets(store, project_id)
    used_project_cues: set[tuple[str, int]] = set()
    used_project_counts: dict[str, int] = {}
    used_fl_shots: set[str] = set()
    used_fl_films: dict[str, int] = {}
    last_project_fid = ""
    last_fl_film = ""

    placements: list[dict[str, Any]] = []
    for slot_idx, (beat, vquery) in enumerate(zip(beats, beat_queries)):
        tl_start = beat["timeline_start_sec"]
        dur = beat["duration_sec"]
        beat_tokens = _extract_tokens(f"{beat.get('spoken_text', '')} {vquery}")

        # --- Score Pool 1: Project AI Assets (semantic cue ranking + anti-consecutive-repeat) ---
        best_proj: tuple[float, dict[str, Any], int, dict[str, Any]] | None = None
        for asset in project_assets:
            score = 0.0
            if any(abs(csec - tl_start) <= 30.0 for csec in asset["covered_secs"]):
                score += 5.0
            overlap = len(beat_tokens & asset["tokens"])
            score += min(4.5, overlap * 1.1)
            if score < 1.8:
                score = 0.8
            # Penalize back-to-back repeat of the exact same video file and overuse
            if asset["file_id"] == last_project_fid:
                score -= 2.8
            score -= used_project_counts.get(asset["file_id"], 0) * 0.45

            cues = _ensure_asset_cues(store, project_id, asset)
            avail = [(ci, c) for ci, c in enumerate(cues) if (asset["file_id"], ci) not in used_project_cues]
            if not avail:
                continue
            # Pick the semantically best-matching unused cue instead of blindly grabbing avail[0]
            avail.sort(
                key=lambda pair: len(beat_tokens & _extract_tokens(str(pair[1].get("label") or ""))),
                reverse=True,
            )
            ci, cue = avail[0]
            cue_bonus = min(2.0, len(beat_tokens & _extract_tokens(str(cue.get("label") or ""))) * 0.8)
            total_score = score + cue_bonus
            if best_proj is None or total_score > best_proj[0]:
                best_proj = (total_score, asset, ci, cue)

        # --- Score Pool 2: Local Z:\FilmLibrary (8765) with micro-clip & anti-repeat penalties ---
        best_fl: dict[str, Any] | None = None
        try:
            fl_res = media_integrations.search_film_library_shots(query=vquery, limit=6)
            fl_shots = fl_res.get("shots") or []
        except Exception:
            fl_shots = []
        for s in fl_shots:
            sid = str(s.get("shot_id") or "")
            if not sid or sid in used_fl_shots:
                continue
            film_name = str(s.get("film") or "")
            shot_dur = float(s.get("duration_sec") or 0.0)
            penalty = used_fl_films.get(film_name, 0) * 0.10
            if film_name and film_name == last_fl_film:
                penalty += 0.22
            if 0.0 < shot_dur < 3.2:
                penalty += 0.25
            adj_score = float(s.get("score") or 0.0) - penalty
            if best_fl is None or adj_score > best_fl["_adj_score"]:
                best_fl = {**s, "_adj_score": adj_score}

        # --- Decide Winner: blend Project AI Assets (when strongly targeted) + FilmLibrary visual shots ---
        use_project = False
        if best_proj is not None and best_fl is None:
            use_project = True
        elif best_proj is not None and best_fl is not None:
            if best_proj[0] >= 4.5 or (best_proj[0] >= 2.2 and slot_idx % 2 == 0):
                use_project = True

        if use_project and best_proj is not None:
            _, asset, ci, cue = best_proj
            used_project_cues.add((asset["file_id"], ci))
            used_project_counts[asset["file_id"]] = used_project_counts.get(asset["file_id"], 0) + 1
            last_project_fid = asset["file_id"]
            src_in = max(0.0, float(cue.get("start_sec") or 0.0))
            cue_dur = float(cue.get("end_sec") or (src_in + dur)) - src_in
            clip_dur = round(min(dur, max(2.4, cue_dur)) if cue_dur >= 2.2 else dur, 3)
            placements.append(
                {
                    "slot_index": slot_idx,
                    "timeline_start_sec": tl_start,
                    "duration_sec": clip_dur,
                    "timecode": clip_asset_search.format_sec_tc(tl_start),
                    "spoken_text": (beat.get("spoken_text") or "")[:90],
                    "visual_query": vquery,
                    "source_kind": "project_asset",
                    "source_title": asset["title"],
                    "shot_label": str(cue.get("label") or asset["scenes_to_clip"] or asset["title"])[:64],
                    "source_in_sec": round(src_in, 3),
                    "virtual_path": asset["virtual_path"],
                    "file_url": asset["file_url"],
                    "bytes": asset["bytes"],
                    "proxy_path": asset["proxy_path"],
                    "proxy_url": asset["proxy_url"],
                    "proxy_bytes": asset["proxy_bytes"],
                    "bin_category": asset["category"],
                }
            )
        elif best_fl is not None:
            sid = str(best_fl["shot_id"])
            film_name = str(best_fl.get("film") or "镜头库")
            try:
                ing = media_integrations.ingest_library_shot(
                    store,
                    shot_id=sid,
                    film=film_name,
                    timecode=str(best_fl.get("timecode") or ""),
                )
            except Exception:
                continue
            used_fl_shots.add(sid)
            used_fl_films[film_name] = used_fl_films.get(film_name, 0) + 1
            last_fl_film = film_name
            shot_dur = float(best_fl.get("duration_sec") or dur)
            clip_dur = round(min(dur, max(2.2, shot_dur)) if shot_dur >= 2.0 else dur, 3)
            placements.append(
                {
                    "slot_index": slot_idx,
                    "timeline_start_sec": tl_start,
                    "duration_sec": clip_dur,
                    "timecode": clip_asset_search.format_sec_tc(tl_start),
                    "spoken_text": (beat.get("spoken_text") or "")[:90],
                    "visual_query": vquery,
                    "source_kind": "film_library",
                    "source_title": film_name,
                    "shot_label": (str(best_fl.get("description") or best_fl.get("dialogue") or vquery).strip())[:64],
                    "source_in_sec": 0.0,
                    "virtual_path": ing["virtual_path"],
                    "file_url": ing["file_url"],
                    "bytes": int(ing["bytes"]),
                    "proxy_path": ing.get("proxy_path", ""),
                    "proxy_url": ing.get("proxy_url", ""),
                    "proxy_bytes": int(ing.get("proxy_bytes") or 0),
                    "bin_category": "film_library",
                }
            )

    if not placements:
        raise gateway.Failure("未能在当前工程 AI 素材或本地镜头库中匹配到可用画面，请先导入素材或确认 8765 镜头库在线。", 404)

    proj_count = sum(1 for p in placements if p["source_kind"] == "project_asset")
    lib_count = sum(1 for p in placements if p["source_kind"] == "film_library")
    return {
        "ok": True,
        "start_sec": round(start_sec, 3),
        "end_sec": round(end_sec, 3),
        "count": len(placements),
        "project_asset_count": proj_count,
        "film_library_count": lib_count,
        "placements": placements,
    }
