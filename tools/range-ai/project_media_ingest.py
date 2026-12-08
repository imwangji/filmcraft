"""One-click YouTube / public video ingest into the active FilmCraft MAJI TV project.

Pipeline per card:
1. `search_candidates`: fast `yt-dlp` Top-3 candidate search annotated with global `video_id` cache hits.
2. `enqueue_project_ingest`: non-blocking background worker that:
   - Reuses an already-downloaded file in `Storage.files_root` by `video_id` when available (0s reuse).
   - Otherwise downloads 1080p MP4 + official/auto `.srt` subtitles via `yt-dlp` (with system proxy & saved cookies).
   - Registers the MP4 directly into `Storage` and waits for its 720p editing proxy.
   - Extracts 2~4 clickable highlight cue timecodes from the subtitles matching `scenes_to_clip`.
   - Persists the imported file link + highlight cues right inside `<projects_root>/<project_id>/source_plan.json`.
3. `promote_to_film_library`: copies an already-ingested MP4 (+ cached `.srt`) into `Z:\\FilmLibrary\\Films\\YouTube\\`
   without re-downloading, and updates `in_local_library` in `source_plan.json`.
"""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import threading
import time
from typing import Any
from urllib.parse import parse_qs, urlparse
import uuid

import gateway
import media_downloader
import source_planner
import storage as storage_mod

_INDEX_LOCK = threading.Lock()
_JOBS_LOCK = threading.Lock()
_JOBS: dict[str, dict[str, Any]] = {}
_JOB_ORDER: list[str] = []
_EXECUTOR = ThreadPoolExecutor(max_workers=2, thread_name_prefix="majitv-ingest")

SUBTITLE_CACHE_NAME = ".subtitles.srt"
INDEX_FILE_NAME = ".youtube_index.json"
SRT_TIMING_RE = re.compile(
    r"(\d{1,2}):(\d{2}):(\d{2})[,.](\d{1,3})\s*-->\s*(\d{1,2}):(\d{2}):(\d{2})[,.](\d{1,3})"
)
VTT_SHORT_TIMING_RE = re.compile(
    r"(\d{1,2}):(\d{2})[.,](\d{1,3})\s*-->\s*(\d{1,2}):(\d{2})[.,](\d{1,3})"
)


def extract_video_id(url: str) -> str:
    """Return a stable canonical ID for YouTube URLs or a deterministic URL hash for other public URLs."""
    raw = (url or "").strip()
    if not raw:
        return ""
    parsed = urlparse(raw)
    host = (parsed.hostname or "").lower()
    if "youtu.be" in host:
        seg = parsed.path.strip("/").split("/")[0]
        if seg and re.fullmatch(r"[A-Za-z0-9_-]{6,20}", seg):
            return f"yt:{seg}"
    if "youtube.com" in host:
        qs = parse_qs(parsed.query)
        vid = (qs.get("v") or [""])[0].strip()
        if vid and re.fullmatch(r"[A-Za-z0-9_-]{6,20}", vid):
            return f"yt:{vid}"
        parts = [p for p in parsed.path.split("/") if p]
        if len(parts) >= 2 and parts[0] in {"shorts", "live", "embed"} and re.fullmatch(r"[A-Za-z0-9_-]{6,20}", parts[1]):
            return f"yt:{parts[1]}"
    return "url:" + hashlib.sha256(raw.encode("utf-8")).hexdigest()[:16]


def _index_path(store: storage_mod.Storage) -> Path:
    return store.files_root / INDEX_FILE_NAME


def _load_index(store: storage_mod.Storage) -> dict[str, dict[str, Any]]:
    path = _index_path(store)
    if not path.is_file():
        return {}
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
        return data if isinstance(data, dict) else {}
    except (OSError, json.JSONDecodeError):
        return {}


def _save_index(store: storage_mod.Storage, index: dict[str, dict[str, Any]]) -> None:
    path = _index_path(store)
    tmp = path.with_suffix(".json.tmp")
    tmp.write_text(json.dumps(index, ensure_ascii=False, indent=2), encoding="utf-8")
    os.replace(tmp, path)


def lookup_cached_video(store: storage_mod.Storage, video_key: str) -> dict[str, Any] | None:
    if not video_key:
        return None
    with _INDEX_LOCK:
        index = _load_index(store)
        entry = index.get(video_key)
    if not isinstance(entry, dict):
        return None
    file_id = str(entry.get("file_id") or "").strip()
    if not file_id:
        return None
    try:
        file_path, clean_name, size = store.resolve_file(file_id)
    except gateway.Failure:
        return None
    return {
        "file_id": file_id,
        "name": clean_name,
        "path": storage_mod.virtual_file_path(file_id, clean_name),
        "url": storage_mod.file_api_url(file_id, clean_name),
        "bytes": size,
        "file_path": file_path,
        "source_url": str(entry.get("source_url") or ""),
        "title": str(entry.get("title") or clean_name),
    }


def record_cached_video(store: storage_mod.Storage, video_key: str, record: dict[str, Any], *, source_url: str, title: str) -> None:
    if not video_key:
        return
    with _INDEX_LOCK:
        index = _load_index(store)
        index[video_key] = {
            "file_id": record["id"],
            "name": record["name"],
            "path": record["path"],
            "url": record["url"],
            "bytes": record["bytes"],
            "source_url": source_url,
            "title": title,
            "updated_at": datetime.now(timezone.utc).isoformat(),
        }
        _save_index(store, index)


def search_candidates(store: storage_mod.Storage, query: str, limit: int = 3) -> dict[str, Any]:
    """Search public video candidates via `yt-dlp` and tag any video already downloaded locally."""
    count = max(1, min(5, int(limit or 3)))
    raw = media_downloader.search_videos(query, limit=count)
    annotated: list[dict[str, Any]] = []
    for item in raw.get("results") or []:
        url = str(item.get("url") or "")
        vid_key = extract_video_id(url)
        cached = lookup_cached_video(store, vid_key)
        annotated.append({
            **item,
            "video_key": vid_key,
            "already_downloaded": cached is not None,
            "existing_file_id": cached["file_id"] if cached else "",
        })
    return {
        "query": raw.get("query") or query,
        "count": len(annotated),
        "results": annotated,
        "cookies_configured": bool(raw.get("cookies_configured")),
    }


def format_cue_tc(seconds: float) -> str:
    total = max(0, int(round(seconds)))
    hours, rem = divmod(total, 3600)
    mins, secs = divmod(rem, 60)
    if hours > 0:
        return f"{hours:d}:{mins:02d}:{secs:02d}"
    return f"{mins:02d}:{secs:02d}"


def parse_subtitle_blocks(raw_text: str) -> list[dict[str, Any]]:
    """Parse SRT or VTT subtitle text into clean timestamped text blocks."""
    cleaned = (raw_text or "").replace("\r\n", "\n").replace("\r", "\n").lstrip("\ufeff")
    if not cleaned.strip():
        return []
    blocks: list[dict[str, Any]] = []
    for chunk in re.split(r"\n\s*\n", cleaned):
        lines = [ln.strip() for ln in chunk.splitlines() if ln.strip()]
        if not lines:
            continue
        timing_idx = -1
        start_sec = 0.0
        end_sec = 0.0
        for i, ln in enumerate(lines):
            m = SRT_TIMING_RE.search(ln)
            if m:
                h1, m1, s1, ms1, h2, m2, s2, ms2 = m.groups()
                start_sec = int(h1) * 3600 + int(m1) * 60 + int(s1) + int(ms1.ljust(3, "0")[:3]) / 1000.0
                end_sec = int(h2) * 3600 + int(m2) * 60 + int(s2) + int(ms2.ljust(3, "0")[:3]) / 1000.0
                timing_idx = i
                break
            m2_short = VTT_SHORT_TIMING_RE.search(ln)
            if m2_short:
                m1, s1, ms1, m2, s2, ms2 = m2_short.groups()
                start_sec = int(m1) * 60 + int(s1) + int(ms1.ljust(3, "0")[:3]) / 1000.0
                end_sec = int(m2) * 60 + int(s2) + int(ms2.ljust(3, "0")[:3]) / 1000.0
                timing_idx = i
                break
        if timing_idx < 0:
            continue
        text_lines = lines[timing_idx + 1 :]
        text = re.sub(r"<[^>]+>", "", " ".join(text_lines)).strip()
        text = re.sub(r"\s+", " ", text)
        if not text:
            continue
        blocks.append({
            "start_sec": round(start_sec, 2),
            "end_sec": round(max(end_sec, start_sec + 1.0), 2),
            "timecode": format_cue_tc(start_sec),
            "text": text,
        })
    return blocks


def _fallback_highlight_cues(blocks: list[dict[str, Any]], scenes_to_clip: str) -> list[dict[str, Any]]:
    """Deterministic keyword-overlap cue picker when LLM is unavailable or skipped."""
    if not blocks:
        return []
    # Build tokens (English words >= 3 chars or Chinese bigrams/chunks)
    tokens: set[str] = set()
    for w in re.findall(r"[A-Za-z0-9]{3,}", (scenes_to_clip or "").lower()):
        tokens.add(w)
    for zh in re.findall(r"[\u4e00-\u9fff]{2,}", scenes_to_clip or ""):
        for i in range(len(zh) - 1):
            tokens.add(zh[i : i + 2])

    scored: list[tuple[int, int, dict[str, Any]]] = []
    for idx, blk in enumerate(blocks):
        txt_lower = blk["text"].lower()
        hits = sum(1 for tok in tokens if tok in txt_lower) if tokens else 0
        scored.append((hits, -idx, blk))
    scored.sort(reverse=True)

    picked: list[dict[str, Any]] = []
    min_gap = 20.0
    for hits, _, blk in scored:
        if hits <= 0 and picked:
            break
        if any(abs(blk["start_sec"] - p["start_sec"]) < min_gap for p in picked):
            continue
        snippet = blk["text"][:36].rstrip(" ,.;，。；")
        if len(blk["text"]) > 36:
            snippet += "…"
        picked.append({
            "start_sec": blk["start_sec"],
            "end_sec": blk["end_sec"],
            "timecode": blk["timecode"],
            "label": snippet,
        })
        if len(picked) >= 3:
            break

    # If no keyword overlapped (e.g. English subtitle vs Chinese scenes_to_clip), pick 3 evenly spaced anchor moments.
    if not picked:
        n = len(blocks)
        sample_indices = sorted({min(n - 1, int(n * frac)) for frac in (0.12, 0.45, 0.78)})
        for idx in sample_indices[:3]:
            blk = blocks[idx]
            snippet = blk["text"][:36].rstrip(" ,.;，。；")
            if len(blk["text"]) > 36:
                snippet += "…"
            picked.append({
                "start_sec": blk["start_sec"],
                "end_sec": blk["end_sec"],
                "timecode": blk["timecode"],
                "label": snippet,
            })

    picked.sort(key=lambda c: c["start_sec"])
    return picked


def extract_highlight_cues(srt_text: str, scenes_to_clip: str, title: str) -> list[dict[str, Any]]:
    """Extract 2~4 clickable highlight cue moments from downloaded subtitles aligned to `scenes_to_clip`."""
    blocks = parse_subtitle_blocks(srt_text)
    if not blocks:
        return []

    # Condense subtitle lines into <= 6000 chars for fast LLM cue extraction
    step = max(1, len(blocks) // 90)
    sampled = blocks[::step]
    transcript_lines = "\n".join(f"[{b['timecode']} | {b['start_sec']}s] {b['text'][:120]}" for b in sampled[:100])
    max_sec = max(b["end_sec"] for b in blocks)

    sys_prompt = (
        "你是视频剪辑素材定位助手。根据下载视频的字幕时间戳与剪辑师想要剪取的画面描述，"
        "挑出 2~4 个最值得跳转查看的高光时间点。严格输出合法 JSON 对象，不要 Markdown 代码块。"
    )
    user_prompt = (
        f"视频标题：{title}\n"
        f"目标画面描述：{scenes_to_clip or title}\n\n"
        f"视频字幕（带秒数）：\n{transcript_lines[:6000]}\n\n"
        "请返回 JSON：\n"
        '{"cues": [{"start_sec": 72.0, "end_sec": 95.0, "label": "8~20字中文简短画面说明"}]}'
    )
    try:
        obj, _ = source_planner._call_llm_for_plan(sys_prompt, user_prompt)
        raw_cues = obj.get("cues")
        if isinstance(raw_cues, list):
            out: list[dict[str, Any]] = []
            for entry in raw_cues[:4]:
                if not isinstance(entry, dict):
                    continue
                try:
                    start_sec = max(0.0, min(max_sec, float(entry.get("start_sec", 0.0))))
                    end_sec = max(start_sec + 2.0, min(max_sec, float(entry.get("end_sec", start_sec + 12.0))))
                except (TypeError, ValueError):
                    continue
                label = str(entry.get("label") or "").strip()[:48]
                if not label:
                    continue
                out.append({
                    "start_sec": round(start_sec, 2),
                    "end_sec": round(end_sec, 2),
                    "timecode": format_cue_tc(start_sec),
                    "label": label,
                })
            if out:
                out.sort(key=lambda c: c["start_sec"])
                return out
    except Exception:
        pass

    return _fallback_highlight_cues(blocks, scenes_to_clip)


def _persist_card_import_state(
    store: storage_mod.Storage,
    project_id: str,
    card_key: str,
    updates: dict[str, Any],
) -> None:
    """Update the matching card entry inside `<projects_root>/<project_id>/source_plan.json` atomically."""
    if not project_id or not card_key or ":" not in card_key:
        return
    cat_key, idx_str = card_key.split(":", 1)
    if cat_key not in source_planner.CATEGORY_KEYS:
        return
    try:
        idx = int(idx_str)
    except ValueError:
        return
    doc = source_planner.load_project_source_plan(store.projects_root, project_id)
    if not doc:
        return
    items = doc.get(cat_key)
    if not isinstance(items, list) or not (0 <= idx < len(items)):
        return
    item = items[idx]
    if not isinstance(item, dict):
        return
    item.update(updates)
    if cat_key == "public_materials":
        doc["interviews_talks"] = items
    source_planner.save_project_source_plan(store.projects_root, project_id, doc)


def _read_best_subtitle(stage_dir: Path) -> str:
    subs = [p for p in stage_dir.iterdir() if p.is_file() and p.suffix.lower() in media_downloader.SUBTITLE_EXTS]
    if not subs:
        return ""
    # Prefer Chinese > English > largest subtitle file
    def rank(p: Path) -> tuple[int, int]:
        low = p.name.lower()
        lang_score = 3 if (".zh" in low or "zh-" in low) else (2 if (".en" in low or "en-" in low) else 1)
        return (lang_score, p.stat().st_size)

    best = max(subs, key=rank)
    try:
        return best.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return ""


def _snapshot_job(job: dict[str, Any]) -> dict[str, Any]:
    return {
        "job_id": job["job_id"],
        "project_id": job["project_id"],
        "card_key": job["card_key"],
        "category": job["category"],
        "url": job["url"],
        "title": job["title"],
        "status": job["status"],
        "stage_label": job["stage_label"],
        "percent": round(float(job["percent"]), 1),
        "speed": job["speed"],
        "eta": job["eta"],
        "file_id": job["file_id"],
        "name": job["name"],
        "virtual_path": job["virtual_path"],
        "file_url": job["file_url"],
        "bytes": job["bytes"],
        "proxy_status": job["proxy_status"],
        "proxy_path": job["proxy_path"],
        "proxy_url": job["proxy_url"],
        "proxy_bytes": job["proxy_bytes"],
        "highlight_cues": job["highlight_cues"],
        "reused_cache": job["reused_cache"],
        "needs_cookies": job["needs_cookies"],
        "error": job["error"],
        "created_at": job["created_at"],
    }


def _update_job(job_id: str, **fields: Any) -> None:
    with _JOBS_LOCK:
        job = _JOBS.get(job_id)
        if job:
            job.update(fields)


def _is_cookie_error(stderr_lines: list[str]) -> bool:
    joined = "\n".join(stderr_lines).lower()
    return (
        "cookies are no longer valid" in joined
        or "have likely been rotated" in joined
        or "sign in to confirm you" in joined
        or "confirm you're not a bot" in joined
        or "confirm you’re not a bot" in joined
        or "only images are available" in joined
        or "requested format is not available" in joined
        or ("cookies" in joined and "authentication" in joined)
    )


def _is_format_retryable(stderr_lines: list[str]) -> bool:
    joined = "\n".join(stderr_lines).lower()
    return (
        "requested format is not available" in joined
        or "no video formats found" in joined
        or "only images are available" in joined
    )


def _run_ytdlp_attempt(
    job_id: str,
    url: str,
    stage_dir: Path,
    *,
    fmt: str,
    sort_spec: str = "",
    extra_args: list[str] | None = None,
) -> tuple[int, list[str]]:
    cmd = [
        *media_downloader._ytdlp_base_cmd(),
        "--newline",
        "--no-playlist",
        "--progress-template",
        "download:PROGRESS|%(progress._percent_str)s|%(progress._speed_str)s|%(progress._eta_str)s",
        "-f",
        fmt,
        *(["-S", sort_spec] if sort_spec else []),
        "--merge-output-format",
        "mp4",
        "--remux-video",
        "mp4",
        "--restrict-filenames",
        "--trim-filenames",
        "90",
        "-o",
        str(stage_dir / "%(title).80s_[%(id)s].%(ext)s"),
        *(extra_args or []),
        *media_downloader.cookies_args_isolated(stage_dir),
        "--",
        url,
    ]
    stderr_lines: list[str] = []
    proc = subprocess.Popen(
        cmd,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        encoding="utf-8",
        errors="replace",
        creationflags=media_downloader.WINDOWLESS,
    )
    assert proc.stdout is not None
    for raw_line in proc.stdout:
        line = raw_line.strip()
        if not line:
            continue
        if line.startswith("PROGRESS|"):
            parts = line.split("|", 3)
            if len(parts) == 4:
                m = media_downloader.PERCENT_RE.search(parts[1])
                pct = min(99.0, float(m.group(1))) if m else 0.0
                spd = parts[2].strip() if parts[2].strip() not in {"NA", "Unknown"} else ""
                eta = parts[3].strip() if parts[3].strip() not in {"NA", "Unknown"} else ""
                _update_job(
                    job_id,
                    status="downloading",
                    stage_label=f"正在下载视频与字幕 {pct:.0f}%",
                    percent=round(pct * 0.72, 1),
                    speed=spd,
                    eta=eta,
                )
        else:
            stderr_lines.append(line)
            if len(stderr_lines) > 100:
                stderr_lines = stderr_lines[-100:]
    rc = proc.wait()
    return rc, stderr_lines


def _fetch_subtitles_best_effort(url: str, stage_dir: Path) -> str:
    """Fetch at most one non-fatal subtitle track after video download so HTTP 429 on subtitles never aborts video download."""
    sub_dir = stage_dir / ".subs"
    sub_dir.mkdir(parents=True, exist_ok=True)
    cmd = [
        *media_downloader._ytdlp_base_cmd(),
        "--skip-download",
        "--no-playlist",
        "--ignore-errors",
        "--write-subs",
        "--write-auto-subs",
        "--sub-langs",
        "en,zh",
        "--convert-subs",
        "srt",
        "--restrict-filenames",
        "--trim-filenames",
        "80",
        "-o",
        str(sub_dir / "sub.%(ext)s"),
        *media_downloader.cookies_args_isolated(sub_dir),
        "--",
        url,
    ]
    try:
        subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            creationflags=media_downloader.WINDOWLESS,
            timeout=20,
        )
    except Exception:
        return ""
    return _read_best_subtitle(sub_dir)


def _download_with_ytdlp(job_id: str, url: str, stage_dir: Path) -> tuple[Path, str]:
    # Attempt 1: prefer <=1080p MP4/H264+M4A via soft format sort (never hard-fails on WebM/HLS/VP9/AV1).
    rc, stderr_lines = _run_ytdlp_attempt(
        job_id,
        url,
        stage_dir,
        fmt="bv*[height<=1080]+ba/b[height<=1080]/bv*+ba/b",
        sort_spec="res:1080,ext:mp4:m4a,vcodec:h264",
    )
    # Attempt 2: if YouTube's default client returned no playable video format, automatically retry wider clients & unconstrained format.
    if rc != 0 and _is_format_retryable(stderr_lines):
        _update_job(job_id, status="downloading", stage_label="主格式受限，自动切换备用视频流重试…", percent=8.0, speed="", eta="")
        rc2, stderr2 = _run_ytdlp_attempt(
            job_id,
            url,
            stage_dir,
            fmt="bv*+ba/b",
            extra_args=["--extractor-args", "youtube:player_client=tv,web,mweb"],
        )
        rc = rc2
        stderr_lines = stderr_lines + stderr2

    if rc != 0:
        needs_ck = _is_cookie_error(stderr_lines)
        err_msg = media_downloader._friendly_download_error(stderr_lines, rc)
        raise _IngestFailure(err_msg, needs_cookies=needs_ck)

    files = [p for p in stage_dir.iterdir() if p.is_file() and not p.name.startswith(".") and not p.name.endswith((".part", ".ytdl", ".tmp"))]
    videos = [p for p in files if p.suffix.lower() in media_downloader.VIDEO_EXTS]
    if not videos:
        raise _IngestFailure("下载完成后未找到可用的 MP4 视频文件。")
    primary = max(videos, key=lambda p: p.stat().st_size)
    try:
        srt_text = _fetch_subtitles_best_effort(url, stage_dir)
    except Exception:
        srt_text = ""
    return primary, srt_text


class _IngestFailure(RuntimeError):
    def __init__(self, message: str, *, needs_cookies: bool = False):
        super().__init__(message)
        self.needs_cookies = needs_cookies


def _pick_best_candidate(results: list[dict[str, Any]]) -> dict[str, Any] | None:
    if not results:
        return None
    for item in results:
        if item.get("already_downloaded"):
            return item
    for item in results:
        url = str(item.get("url") or "").lower()
        dur = int(item.get("duration_sec") or 0)
        if "/shorts/" not in url and (dur == 0 or dur >= 25):
            return item
    return results[0]


def _run_project_ingest_job(store: storage_mod.Storage, job_id: str) -> None:
    with _JOBS_LOCK:
        job = _JOBS.get(job_id)
        if not job:
            return
        url = job["url"]
        query = job.get("query", "")
        title = job["title"]
        scenes_to_clip = job["scenes_to_clip"]
        project_id = job["project_id"]
        card_key = job["card_key"]
        video_key = job["video_key"]

    stage_dir = Path(tempfile.mkdtemp(prefix=f"majitv-ingest-{job_id}-"))
    try:
        if not url and query:
            _update_job(job_id, status="downloading", stage_label="正在自动匹配最佳 YouTube 视频…", percent=2.0)
            cands = search_candidates(store, query, limit=3)
            best = _pick_best_candidate(cands.get("results") or [])
            if not best or not best.get("url"):
                raise _IngestFailure("未搜索到匹配的公开视频，可点击「选候选」手动粘贴链接。")
            url = media_downloader.validate_public_video_url(str(best["url"]))
            video_key = extract_video_id(url)
            if not title and best.get("title"):
                title = str(best["title"])[:160]
            _update_job(job_id, url=url, video_key=video_key, title=title or str(best.get("title") or url)[:160])

        cached = lookup_cached_video(store, video_key)
        srt_text = ""
        reused = False
        if cached:
            reused = True
            _update_job(job_id, status="proxying", stage_label="命中本地缓存，直接复用素材…", percent=78.0, reused_cache=True)
            file_id = cached["file_id"]
            clean_name = cached["name"]
            virtual_path = cached["path"]
            file_url = cached["url"]
            file_bytes = cached["bytes"]
            sub_file = store.files_root / file_id / SUBTITLE_CACHE_NAME
            if sub_file.is_file():
                try:
                    srt_text = sub_file.read_text(encoding="utf-8", errors="replace")
                except OSError:
                    srt_text = ""
            proxy_status = store.ensure_proxy(file_id)
        else:
            _update_job(job_id, status="downloading", stage_label="正在下载 1080p 视频与字幕…", percent=4.0)
            video_path, srt_text = _download_with_ytdlp(job_id, url, stage_dir)
            _update_job(job_id, status="ingesting", stage_label="正在写入项目文件库…", percent=74.0, speed="", eta="")
            record = store.ingest_local_file(video_path, video_path.name, move=True)
            file_id = record["id"]
            clean_name = record["name"]
            virtual_path = record["path"]
            file_url = record["url"]
            file_bytes = record["bytes"]
            proxy_status = record.get("proxy") or {}
            if srt_text.strip():
                try:
                    (store.files_root / file_id / SUBTITLE_CACHE_NAME).write_text(srt_text, encoding="utf-8")
                except OSError:
                    pass
            record_cached_video(store, video_key, record, source_url=url, title=title or clean_name)

        # Wait briefly for 720p proxy generation so playback & scrubbing are immediately smooth.
        deadline = time.monotonic() + 180.0
        while str(proxy_status.get("status") or "") in {"queued", "running"} and time.monotonic() < deadline:
            p_frac = float(proxy_status.get("progress") or 0.0)
            pct = 76.0 + min(1.0, max(0.0, p_frac)) * 16.0
            _update_job(
                job_id,
                status="proxying",
                stage_label=f"正在生成 720p 流畅代理 {int(round(p_frac * 100))}%…",
                percent=round(pct, 1),
            )
            time.sleep(0.45)
            proxy_status = store.get_proxy_status(file_id)

        p_state = str(proxy_status.get("status") or "skipped")
        p_path = str(proxy_status.get("path") or "") if p_state == "ready" else ""
        p_url = str(proxy_status.get("url") or "") if p_state == "ready" else ""
        p_bytes = int(proxy_status.get("bytes") or 0) if p_state == "ready" else 0

        cues: list[dict[str, Any]] = []
        if srt_text.strip():
            _update_job(job_id, status="analyzing_cues", stage_label="正在根据字幕定位高光时间点…", percent=94.0)
            cues = extract_highlight_cues(srt_text, scenes_to_clip, title or clean_name)

        _persist_card_import_state(
            store,
            project_id,
            card_key,
            {
                "imported_file_id": file_id,
                "imported_name": clean_name,
                "imported_virtual_path": virtual_path,
                "imported_file_url": file_url,
                "imported_bytes": file_bytes,
                "imported_source_url": url,
                "imported_proxy_path": p_path,
                "imported_proxy_url": p_url,
                "imported_proxy_bytes": p_bytes,
                "highlight_cues": cues,
            },
        )

        _update_job(
            job_id,
            status="done",
            stage_label="已导入工程素材箱",
            percent=100.0,
            speed="",
            eta="",
            file_id=file_id,
            name=clean_name,
            virtual_path=virtual_path,
            file_url=file_url,
            bytes=file_bytes,
            proxy_status=p_state,
            proxy_path=p_path,
            proxy_url=p_url,
            proxy_bytes=p_bytes,
            highlight_cues=cues,
            reused_cache=reused,
        )
    except _IngestFailure as exc:
        _update_job(
            job_id,
            status="failed",
            stage_label="下载失败",
            error=str(exc),
            needs_cookies=exc.needs_cookies,
            speed="",
            eta="",
        )
    except Exception as exc:
        _update_job(
            job_id,
            status="failed",
            stage_label="导入失败",
            error=str(exc)[:280],
            speed="",
            eta="",
        )
    finally:
        shutil.rmtree(stage_dir, ignore_errors=True)


def enqueue_project_ingest(
    store: storage_mod.Storage,
    *,
    project_id: str,
    card_key: str,
    url: str = "",
    query: str = "",
    title: str = "",
    scenes_to_clip: str = "",
    category: str = "youtube_videos",
) -> dict[str, Any]:
    """Queue a non-blocking download & project-ingest job (accepts direct `url` OR search `query` for 1-click auto-pick)."""
    raw_url = (url or "").strip()
    raw_query = (query or "").strip()
    if raw_url:
        clean_url = media_downloader.validate_public_video_url(raw_url)
        video_key = extract_video_id(clean_url)
    elif raw_query:
        clean_url = ""
        video_key = ""
    else:
        raise gateway.Failure("请提供有效的视频链接或搜索关键词。", 400)

    job_id = uuid.uuid4().hex[:10]
    job: dict[str, Any] = {
        "job_id": job_id,
        "project_id": (project_id or "").strip(),
        "card_key": (card_key or "").strip(),
        "category": (category or "youtube_videos").strip(),
        "url": clean_url,
        "query": raw_query[:240],
        "video_key": video_key,
        "title": (title or raw_query or clean_url).strip()[:160],
        "scenes_to_clip": (scenes_to_clip or "").strip()[:600],
        "status": "queued",
        "stage_label": "排队准备下载…",
        "percent": 0.0,
        "speed": "",
        "eta": "",
        "file_id": "",
        "name": "",
        "virtual_path": "",
        "file_url": "",
        "bytes": 0,
        "proxy_status": "",
        "proxy_path": "",
        "proxy_url": "",
        "proxy_bytes": 0,
        "highlight_cues": [],
        "reused_cache": False,
        "needs_cookies": False,
        "error": "",
        "created_at": datetime.now(timezone.utc).isoformat(),
    }
    with _JOBS_LOCK:
        _JOBS[job_id] = job
        _JOB_ORDER.append(job_id)
        while len(_JOB_ORDER) > 64:
            old = _JOB_ORDER.pop(0)
            _JOBS.pop(old, None)
    _EXECUTOR.submit(_run_project_ingest_job, store, job_id)
    return {"job": _snapshot_job(job)}


def enqueue_project_ingest_batch(
    store: storage_mod.Storage,
    *,
    project_id: str,
    items: list[dict[str, Any]],
) -> dict[str, Any]:
    """Queue 1-click batch download & project import for every pending card in a category tab."""
    if not isinstance(items, list) or not items:
        raise gateway.Failure("没有待下载的视频条目。", 400)
    pid = (project_id or "").strip()
    active_keys: set[str] = set()
    with _JOBS_LOCK:
        for job in _JOBS.values():
            if (not pid or job["project_id"] == pid) and job["status"] in {"queued", "downloading", "ingesting", "proxying", "analyzing_cues"}:
                if job["card_key"]:
                    active_keys.add(job["card_key"])

    queued: list[dict[str, Any]] = []
    for entry in items[:24]:
        if not isinstance(entry, dict):
            continue
        card_key = str(entry.get("card_key") or "").strip()
        if card_key and card_key in active_keys:
            continue
        url = str(entry.get("url") or "").strip()
        query = str(entry.get("query") or entry.get("title") or "").strip()
        if not url and not query:
            continue
        res = enqueue_project_ingest(
            store,
            project_id=pid,
            card_key=card_key,
            url=url,
            query=query,
            title=str(entry.get("title") or ""),
            scenes_to_clip=str(entry.get("scenes_to_clip") or ""),
            category=str(entry.get("category") or "youtube_videos"),
        )
        queued.append(res["job"])
        if card_key:
            active_keys.add(card_key)
    return {"jobs": queued, "queued_count": len(queued)}


def list_project_ingest_jobs(project_id: str = "") -> dict[str, Any]:
    pid = (project_id or "").strip()
    with _JOBS_LOCK:
        jobs = [
            _snapshot_job(_JOBS[jid])
            for jid in reversed(_JOB_ORDER)
            if jid in _JOBS and (not pid or _JOBS[jid]["project_id"] == pid)
        ]
    has_active = any(j["status"] in {"queued", "downloading", "ingesting", "proxying", "analyzing_cues"} for j in jobs)
    ck = media_downloader.get_cookies_status()
    return {
        "jobs": jobs,
        "has_active": has_active,
        "cookies_configured": ck["configured"],
        "cookies_count": ck["entry_count"],
    }


def promote_to_film_library(
    store: storage_mod.Storage,
    *,
    project_id: str,
    card_key: str,
    file_id: str,
    category: str = "youtube",
) -> dict[str, Any]:
    """Copy an already-ingested project MP4 (and cached SRT) into `Z:\\FilmLibrary\\Films\\` with zero re-download."""
    src_path, clean_name, _ = store.resolve_file(file_id)
    folder = "Interviews" if category == "public_materials" else "YouTube"
    films_root = media_downloader.films_dir()
    dest_dir = (films_root / folder).resolve()
    if not dest_dir.is_relative_to(films_root.resolve()):
        raise gateway.Failure("镜头库目标目录无效。", 400)
    dest_dir.mkdir(parents=True, exist_ok=True)
    target_video = media_downloader._unique_target(dest_dir, clean_name)
    tmp_video = dest_dir / f".promote-{uuid.uuid4().hex[:6]}.tmp"
    try:
        shutil.copy2(src_path, tmp_video)
        os.replace(tmp_video, target_video)
    except OSError as exc:
        tmp_video.unlink(missing_ok=True)
        raise gateway.Failure(f"存入镜头库失败：{exc}", 500) from None

    sub_src = store.files_root / file_id / SUBTITLE_CACHE_NAME
    if sub_src.is_file():
        target_sub = dest_dir / f"{target_video.stem}.srt"
        try:
            shutil.copy2(sub_src, target_sub)
        except OSError:
            pass

    rel_match = f"{folder}/{target_video.name}"
    _persist_card_import_state(
        store,
        project_id,
        card_key,
        {
            "in_local_library": True,
            "matched_local_film": rel_match,
        },
    )
    return {
        "ok": True,
        "saved_path": str(target_video),
        "matched_local_film": rel_match,
    }
