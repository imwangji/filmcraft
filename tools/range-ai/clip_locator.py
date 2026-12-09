"""Multi-tier highlight clip locator for imported long-form media (MAJI-46).

Given an already-imported server file (movie, documentary, YouTube video, or public
archive footage), locates 3-5 concrete 5-15s clippable windows matching the source
card's `scenes_to_clip` / `why`:
  Tier 1: Local Z:\\FilmLibrary (127.0.0.1:8765) visual + dialogue semantic search
          when the film is already indexed in the library.
  Tier 2: Sidecar (.srt/.vtt) or embedded subtitle track extraction via ffprobe/ffmpeg
          followed by `project_media_ingest.extract_highlight_cues`.
  Tier 3: Fast ffprobe duration + act/scene-aware candidate window sampling so even raw
          unsubtitled 2-hour movies immediately yield concrete 8-10s preview windows.

Located cues are persisted atomically back into `<projects_root>/<project_id>/source_plan.json`.
"""

from __future__ import annotations

import json
import re
import subprocess
from pathlib import Path
from typing import Any

import media_integrations
import project_media_ingest
import proxies as proxies_mod
import storage as storage_mod


TEXT_SUB_CODECS = frozenset({"subrip", "srt", "ass", "ssa", "mov_text", "webvtt", "text", "tx3g"})
_TITLE_NORM_RE = re.compile(r"[^a-z0-9\u4e00-\u9fff]+")


def _norm_title(text: str) -> str:
    return _TITLE_NORM_RE.sub("", (text or "").lower())


def _probe_video_metadata(video_path: Path) -> tuple[float, list[dict[str, Any]]]:
    """Return `(duration_sec, subtitle_streams)` via ffprobe."""
    ffprobe = proxies_mod.find_ffprobe()
    if not ffprobe or not video_path.is_file():
        return 0.0, []
    try:
        proc = subprocess.run(
            [
                ffprobe,
                "-v",
                "error",
                "-print_format",
                "json",
                "-show_format",
                "-show_streams",
                str(video_path),
            ],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=20,
            check=False,
        )
        if proc.returncode != 0 or not proc.stdout.strip():
            return 0.0, []
        data = json.loads(proc.stdout)
        dur_raw = (data.get("format") or {}).get("duration")
        duration = float(dur_raw) if dur_raw not in (None, "", "N/A") else 0.0
        sub_streams = [
            s
            for s in (data.get("streams") or [])
            if isinstance(s, dict) and s.get("codec_type") == "subtitle"
        ]
        return max(0.0, duration), sub_streams
    except Exception:
        return 0.0, []


def _extract_embedded_subtitle(video_path: Path, sub_streams: list[dict[str, Any]]) -> str:
    """Extract the best text subtitle stream from MKV/MP4 as SRT text."""
    ffmpeg = proxies_mod.find_ffmpeg()
    if not ffmpeg or not sub_streams:
        return ""
    text_streams = [
        (idx, s)
        for idx, s in enumerate(sub_streams)
        if str(s.get("codec_name") or "").lower() in TEXT_SUB_CODECS
    ]
    if not text_streams:
        return ""

    def _rank(pair: tuple[int, dict[str, Any]]) -> tuple[int, int]:
        _, s = pair
        tags = s.get("tags") or {}
        lang = str(tags.get("language") or "").lower()
        title = str(tags.get("title") or "").lower()
        if any(k in lang or k in title for k in ("zh", "chi", "chs", "cht", "chinese", "中文")):
            lang_score = 3
        elif any(k in lang or k in title for k in ("en", "eng", "english")):
            lang_score = 2
        else:
            lang_score = 1
        return (lang_score, -int(s.get("index", 0)))

    text_streams.sort(key=_rank, reverse=True)
    sub_pos = text_streams[0][0]
    try:
        proc = subprocess.run(
            [
                ffmpeg,
                "-v",
                "error",
                "-i",
                str(video_path),
                "-map",
                f"0:s:{sub_pos}",
                "-f",
                "srt",
                "pipe:1",
            ],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=35,
            check=False,
        )
        if proc.returncode == 0 and proc.stdout.strip():
            return proc.stdout
    except Exception:
        pass
    return ""


def _read_sidecar_subtitle(video_path: Path) -> str:
    """Look for a matching .srt / .vtt sidecar in the same folder as `video_path`."""
    parent = video_path.parent
    if not parent.is_dir():
        return ""
    subs = [
        p
        for p in parent.iterdir()
        if p.is_file() and p.suffix.lower() in {".srt", ".vtt", ".ass"}
    ]
    if not subs:
        return ""
    subs.sort(key=lambda p: (".zh" in p.name.lower(), ".en" in p.name.lower(), p.stat().st_size), reverse=True)
    for sub in subs:
        try:
            text = sub.read_text(encoding="utf-8", errors="ignore").strip()
            if text:
                return text
        except OSError:
            continue
    return ""


def _cues_from_film_library(title: str, scenes_to_clip: str, max_cues: int) -> list[dict[str, Any]]:
    """Tier 1: query local Z:\\FilmLibrary (127.0.0.1:8765) for matching shots of this film."""
    query = (scenes_to_clip or title or "").strip()
    if not query:
        return []
    try:
        res = media_integrations.search_film_library_shots(query=query, film_filter=title, limit=max(max_cues * 2, 8))
    except Exception:
        return []
    shots = res.get("results") or []
    if not shots:
        return []
    norm_t = _norm_title(title)
    cues: list[dict[str, Any]] = []
    seen: set[int] = set()
    for shot in shots:
        if not isinstance(shot, dict):
            continue
        film_name = str(shot.get("film_name") or shot.get("film") or "")
        if norm_t and film_name:
            nf = _norm_title(film_name)
            if nf and norm_t not in nf and nf not in norm_t:
                continue
        start = float(shot.get("start_sec") or 0.0)
        end = float(shot.get("end_sec") or (start + 8.0))
        if end <= start + 1.0:
            end = start + 8.0
        bucket = int(start // 6)
        if bucket in seen:
            continue
        seen.add(bucket)
        desc = str(shot.get("description") or shot.get("dialogue") or shot.get("label") or "").strip()
        label = (desc[:44] + "…") if len(desc) > 45 else (desc or f"镜头库匹配镜头 ({project_media_ingest.format_cue_tc(start)})")
        cues.append(
            {
                "start_sec": round(start, 2),
                "end_sec": round(min(end, start + 15.0), 2),
                "timecode": project_media_ingest.format_cue_tc(start),
                "label": label,
            }
        )
        if len(cues) >= max_cues:
            break
    return cues


def _build_scene_sample_cues(duration_sec: float, scenes_to_clip: str, max_cues: int) -> list[dict[str, Any]]:
    """Tier 3: build evenly distributed act-level 8-10s candidate windows skipping intro/outro credits."""
    dur = max(0.0, float(duration_sec or 0.0))
    if dur < 4.0:
        return [
            {
                "start_sec": 0.0,
                "end_sec": round(max(dur, 5.0), 2),
                "timecode": "00:00",
                "label": (scenes_to_clip.strip()[:36] or "开场片段"),
            }
        ]
    count = max(2, min(max_cues, 5))
    if dur < 30.0:
        count = min(count, 3)
    # Skip opening 10% (logos/titles) and closing 12% (end credits) on long-form media
    start_bound = dur * 0.12 if dur >= 120.0 else 0.0
    end_bound = dur * 0.86 if dur >= 120.0 else max(dur - 4.0, 0.0)
    clip_len = 8.0 if dur >= 40.0 else max(3.0, min(6.0, dur / count))
    span = max(0.0, end_bound - start_bound - clip_len)
    act_names = ["开场建置画面", "前段氛围镜头", "中段核心画面", "后段高潮镜头", "收尾情绪空镜"]
    hint = (scenes_to_clip or "").strip().splitlines()[0][:24] if (scenes_to_clip or "").strip() else ""
    cues: list[dict[str, Any]] = []
    for i in range(count):
        frac = (i / (count - 1)) if count > 1 else 0.5
        s = round(start_bound + span * frac, 2)
        e = round(min(dur, s + clip_len), 2)
        if e <= s + 1.0:
            e = round(min(dur, s + 4.0), 2)
        act_label = act_names[i % len(act_names)]
        label = f"{act_label} · {hint}" if hint else act_label
        cues.append(
            {
                "start_sec": s,
                "end_sec": e,
                "timecode": project_media_ingest.format_cue_tc(s),
                "label": label,
            }
        )
    return cues


def locate_highlight_cues(
    store: storage_mod.Storage,
    *,
    project_id: str = "",
    card_key: str = "",
    file_id: str = "",
    title: str = "",
    scenes_to_clip: str = "",
    why: str = "",
    max_cues: int = 5,
) -> dict[str, Any]:
    """Locate clippable 5-15s highlight cues for an imported file and persist to source_plan.json."""
    max_cues = max(2, min(int(max_cues or 5), 6))
    hint = " ".join(part.strip() for part in (scenes_to_clip, why) if part and part.strip())
    cues: list[dict[str, Any]] = []
    source_tier = "none"

    # Tier 1: FilmLibrary semantic shots
    if title or scenes_to_clip:
        cues = _cues_from_film_library(title, scenes_to_clip or why, max_cues)
        if cues:
            source_tier = "film_library"

    # Resolve local video path for Tier 2 & Tier 3
    video_path: Path | None = None
    if file_id:
        try:
            video_path, _, _ = store.resolve_file(file_id)
        except Exception:
            video_path = None

    # Tier 2: Sidecar or embedded subtitle extraction -> semantic highlight cue extraction
    if not cues and video_path is not None:
        srt_text = _read_sidecar_subtitle(video_path)
        duration_sec, sub_streams = _probe_video_metadata(video_path)
        if not srt_text and sub_streams:
            srt_text = _extract_embedded_subtitle(video_path, sub_streams)
        if srt_text:
            cues = project_media_ingest.extract_highlight_cues(srt_text, hint or title, title)[:max_cues]
            if cues:
                source_tier = "subtitle"
        # Tier 3: Fast duration / act sampling fallback
        if not cues:
            cues = _build_scene_sample_cues(duration_sec, scenes_to_clip or title, max_cues)
            source_tier = "scene_sample"
    elif not cues:
        raise ValueError("找不到该片源对应的本地视频文件，请先完成导入。")

    if project_id and card_key:
        project_media_ingest._persist_card_import_state(
            store,
            project_id,
            card_key,
            {"highlight_cues": cues},
        )

    return {
        "ok": True,
        "card_key": card_key,
        "file_id": file_id,
        "source": source_tier,
        "highlight_cues": cues,
        "count": len(cues),
    }
