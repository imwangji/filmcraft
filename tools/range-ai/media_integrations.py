"""Media source integrations for FilmCraft MAJI TV:

1. Internet Archive (`archive.org`) official public-domain / open-access video search & direct ingest.
2. Storyblocks / browser Watch-Folder auto-ingestor (detects newly downloaded 4K B-Roll MP4s in Windows
   Downloads or a custom folder, waits until file write stabilizes, ingests into `Storage` + 720p proxy).
3. Local `Z:\\FilmLibrary` (127.0.0.1:8765) shot search & 0.5s server-local MP4 clip ingest bridge.
"""

from __future__ import annotations

from datetime import datetime, timezone
import json
import os
from pathlib import Path
import re
import shutil
import tempfile
import threading
import time
from typing import Any
from urllib.error import HTTPError, URLError
from urllib.parse import quote, urlencode
from urllib.request import ProxyHandler, Request, build_opener, urlopen
import uuid

import gateway
import media_downloader
import project_media_ingest
import source_planner
import storage as storage_mod

VIDEO_EXTS = {".mp4", ".mov", ".mkv", ".webm", ".m4v"}
TEMP_EXTS = {".crdownload", ".part", ".tmp", ".download", ".ytdl"}
IA_SEARCH_URL = "https://archive.org/advancedsearch.php"
IA_META_URL = "https://archive.org/metadata"
IA_DOWNLOAD_URL = "https://archive.org/download"
IA_DETAILS_URL = "https://archive.org/details"
MAX_IA_BYTES = 2 * 1024 * 1024 * 1024  # 2 GiB safety cap

_WATCH_LOCK = threading.Lock()
_WATCH_STATE: dict[str, Any] = {
    "enabled": False,
    "folder": "",
    "project_id": "",
    "baseline": set(),
    "pending_sizes": {},
    "ingested": [],
    "ingested_keys": set(),
    "last_error": "",
    "thread": None,
}


def _direct_local_opener():
    return build_opener(ProxyHandler({}), gateway.NoRedirect())


# ---------------------------------------------------------------------------
# 1. Internet Archive official REST search & streaming ingest
# ---------------------------------------------------------------------------


def _format_ia_runtime(raw: Any) -> str:
    if raw is None:
        return ""
    s = str(raw).strip()
    if not s:
        return ""
    if ":" in s:
        return s[:10]
    try:
        return media_downloader.format_duration_tc(float(s))
    except ValueError:
        return s[:16]


def _pick_best_ia_mp4(identifier: str, files: list[dict[str, Any]]) -> tuple[str, int, str] | None:
    """Choose the best H.264 / MP4 playable video from an Internet Archive item's file list."""
    candidates: list[tuple[int, int, str, str]] = []
    for entry in files:
        if not isinstance(entry, dict):
            continue
        name = str(entry.get("name") or "").strip()
        if not name or "/" in name and name.startswith("_"):
            continue
        low = name.lower()
        if not low.endswith(".mp4"):
            continue
        if low.endswith(".ia.mp4"):
            # Prefer clean original/h.264 mp4 over tiny derivative thumbnails unless nothing else exists
            rank = 2
        elif "h.264" in str(entry.get("format") or "").lower() or "mpeg4" in str(entry.get("format") or "").lower():
            rank = 4
        else:
            rank = 3
        try:
            size = int(entry.get("size") or 0)
        except (TypeError, ValueError):
            size = 0
        if size <= 0 or size > MAX_IA_BYTES:
            continue
        runtime = _format_ia_runtime(entry.get("length"))
        candidates.append((rank, size, name, runtime))
    if not candidates:
        return None
    # Prefer highest rank, moderate-to-high size (avoid >800MB huge raw masters if a clean <=400MB H.264 exists)
    candidates.sort(key=lambda c: (c[0], 1 if c[1] <= 450 * 1024 * 1024 else 0, c[1]), reverse=True)
    _, size, name, runtime = candidates[0]
    dl_url = f"{IA_DOWNLOAD_URL}/{quote(identifier, safe='')}/{quote(name, safe='/')}"
    return dl_url, size, runtime


def search_ia_videos(store: storage_mod.Storage, query: str, limit: int = 3) -> dict[str, Any]:
    """Search public-domain / open-access MP4 footage on Internet Archive (`archive.org`)."""
    q = (query or "").strip()
    if not q or len(q) > 240:
        raise gateway.Failure("请输入 1～240 字的公开资料搜索关键词。", 400)
    count = max(1, min(6, int(limit or 3)))

    params = urlencode(
        [
            ("q", f"({q}) AND mediatype:movies"),
            ("fl[]", "identifier"),
            ("fl[]", "title"),
            ("fl[]", "creator"),
            ("fl[]", "year"),
            ("fl[]", "downloads"),
            ("fl[]", "runtime"),
            ("sort[]", "downloads desc"),
            ("rows", str(count * 2)),
            ("output", "json"),
        ]
    )
    req = Request(f"{IA_SEARCH_URL}?{params}", headers={"User-Agent": "FilmCraft-MAJITV/1.0"})
    try:
        with urlopen(req, timeout=20) as resp:
            payload = json.loads(resp.read().decode("utf-8"))
    except (HTTPError, URLError, OSError, json.JSONDecodeError) as exc:
        raise gateway.Failure(f"搜索 Internet Archive 失败：{exc}", 502) from None

    docs = ((payload.get("response") or {}).get("docs")) or []
    results: list[dict[str, Any]] = []
    for doc in docs:
        if len(results) >= count:
            break
        if not isinstance(doc, dict):
            continue
        ident = str(doc.get("identifier") or "").strip()
        if not ident:
            continue
        meta_req = Request(f"{IA_META_URL}/{quote(ident, safe='')}/files", headers={"User-Agent": "FilmCraft-MAJITV/1.0"})
        try:
            with urlopen(meta_req, timeout=12) as mresp:
                mdata = json.loads(mresp.read().decode("utf-8"))
            files = mdata.get("result") or []
        except Exception:
            continue
        picked = _pick_best_ia_mp4(ident, files if isinstance(files, list) else [])
        if not picked:
            continue
        dl_url, size, runtime = picked
        title_raw = doc.get("title")
        title = title_raw[0] if isinstance(title_raw, list) and title_raw else str(title_raw or ident)
        creator_raw = doc.get("creator")
        creator = creator_raw[0] if isinstance(creator_raw, list) and creator_raw else str(creator_raw or "Internet Archive")
        year = str(doc.get("year") or "").strip()
        channel = f"{creator} · {year}" if year else str(creator)
        vid_key = f"ia:{ident}"
        cached = project_media_ingest.lookup_cached_video(store, vid_key)
        results.append(
            {
                "id": ident,
                "title": str(title).strip()[:160],
                "channel": channel[:100],
                "duration_sec": 0,
                "duration_tc": runtime or _format_ia_runtime(doc.get("runtime")),
                "size_mb": round(size / (1024 * 1024), 1),
                "url": dl_url,
                "page_url": f"{IA_DETAILS_URL}/{quote(ident, safe='')}",
                "already_downloaded": cached is not None,
                "source": "internet_archive",
            }
        )
    return {"query": q, "count": len(results), "results": results}


def _run_ia_ingest_job(store: storage_mod.Storage, job_id: str) -> None:
    with project_media_ingest._JOBS_LOCK:
        job = project_media_ingest._JOBS.get(job_id)
        if not job:
            return
        url = job["url"]
        title = job["title"]
        project_id = job["project_id"]
        card_key = job["card_key"]
        video_key = job["video_key"]

    stage_dir = Path(tempfile.mkdtemp(prefix=f"majitv-ia-{job_id}-"))
    try:
        cached = project_media_ingest.lookup_cached_video(store, video_key)
        reused = False
        if cached:
            reused = True
            project_media_ingest._update_job(job_id, status="proxying", stage_label="命中本地缓存，直接复用 IA 影像…", percent=78.0, reused_cache=True)
            file_id = cached["file_id"]
            clean_name = cached["name"]
            virtual_path = cached["path"]
            file_url = cached["url"]
            file_bytes = cached["bytes"]
            proxy_status = store.ensure_proxy(file_id)
        else:
            project_media_ingest._update_job(job_id, status="downloading", stage_label="正在从 Internet Archive 下载公版视频…", percent=4.0)
            safe_stem = re.sub(r"[^A-Za-z0-9\u4e00-\u9fff._-]+", "_", title or "archive_video").strip("_")[:70] or "archive_video"
            target = stage_dir / f"{safe_stem}.mp4"
            req = Request(url, headers={"User-Agent": "FilmCraft-MAJITV/1.0"})
            with urlopen(req, timeout=60) as resp:
                total = int(resp.headers.get("Content-Length") or "0")
                if total > MAX_IA_BYTES:
                    raise RuntimeError("Internet Archive 视频超出 2 GB 限制。")
                downloaded = 0
                last_tick = 0.0
                with open(target, "wb") as handle:
                    while True:
                        chunk = resp.read(256 * 1024)
                        if not chunk:
                            break
                        handle.write(chunk)
                        downloaded += len(chunk)
                        if downloaded > MAX_IA_BYTES:
                            raise RuntimeError("Internet Archive 视频超出 2 GB 限制。")
                        now = time.monotonic()
                        if now - last_tick >= 0.35:
                            last_tick = now
                            pct = min(72.0, (downloaded / total) * 72.0) if total > 0 else 35.0
                            mb = downloaded / (1024 * 1024)
                            project_media_ingest._update_job(
                                job_id,
                                status="downloading",
                                stage_label=f"正在从 Internet Archive 下载 {mb:.1f} MB…",
                                percent=round(pct, 1),
                            )
            project_media_ingest._update_job(job_id, status="ingesting", stage_label="正在写入项目文件库…", percent=75.0)
            record = store.ingest_local_file(target, target.name, move=True)
            file_id = record["id"]
            clean_name = record["name"]
            virtual_path = record["path"]
            file_url = record["url"]
            file_bytes = record["bytes"]
            proxy_status = record.get("proxy") or {}
            project_media_ingest.record_cached_video(store, video_key, record, source_url=url, title=title or clean_name)

        deadline = time.monotonic() + 180.0
        while str(proxy_status.get("status") or "") in {"queued", "running"} and time.monotonic() < deadline:
            p_frac = float(proxy_status.get("progress") or 0.0)
            project_media_ingest._update_job(
                job_id,
                status="proxying",
                stage_label=f"正在生成 720p 流畅代理 {int(round(p_frac * 100))}%…",
                percent=round(76.0 + min(1.0, max(0.0, p_frac)) * 20.0, 1),
            )
            time.sleep(0.45)
            proxy_status = store.get_proxy_status(file_id)

        p_state = str(proxy_status.get("status") or "skipped")
        p_path = str(proxy_status.get("path") or "") if p_state == "ready" else ""
        p_url = str(proxy_status.get("url") or "") if p_state == "ready" else ""
        p_bytes = int(proxy_status.get("bytes") or 0) if p_state == "ready" else 0

        project_media_ingest._persist_card_import_state(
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
            },
        )
        project_media_ingest._update_job(
            job_id,
            status="done",
            stage_label="已导入工程素材箱",
            percent=100.0,
            file_id=file_id,
            name=clean_name,
            virtual_path=virtual_path,
            file_url=file_url,
            bytes=file_bytes,
            proxy_status=p_state,
            proxy_path=p_path,
            proxy_url=p_url,
            proxy_bytes=p_bytes,
            reused_cache=reused,
        )
    except Exception as exc:
        project_media_ingest._update_job(job_id, status="failed", stage_label="下载失败", error=str(exc)[:260])
    finally:
        shutil.rmtree(stage_dir, ignore_errors=True)


def enqueue_ia_ingest(
    store: storage_mod.Storage,
    *,
    project_id: str,
    card_key: str,
    identifier: str,
    url: str,
    title: str = "",
) -> dict[str, Any]:
    clean_url = media_downloader.validate_public_video_url(url)
    if "archive.org" not in clean_url.lower():
        raise gateway.Failure("仅支持 archive.org 官方下载直链。", 400)
    ident = re.sub(r"[^A-Za-z0-9._-]+", "", (identifier or "").strip())[:100]
    video_key = f"ia:{ident}" if ident else project_media_ingest.extract_video_id(clean_url)
    job_id = uuid.uuid4().hex[:10]
    job: dict[str, Any] = {
        "job_id": job_id,
        "project_id": (project_id or "").strip(),
        "card_key": (card_key or "").strip(),
        "category": "public_materials",
        "url": clean_url,
        "query": "",
        "video_key": video_key,
        "title": (title or ident or "Internet Archive").strip()[:160],
        "scenes_to_clip": "",
        "status": "queued",
        "stage_label": "排队下载 Internet Archive 视频…",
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
    with project_media_ingest._JOBS_LOCK:
        project_media_ingest._JOBS[job_id] = job
        project_media_ingest._JOB_ORDER.append(job_id)
        while len(project_media_ingest._JOB_ORDER) > 64:
            old = project_media_ingest._JOB_ORDER.pop(0)
            project_media_ingest._JOBS.pop(old, None)
    project_media_ingest._EXECUTOR.submit(_run_ia_ingest_job, store, job_id)
    return {"job": project_media_ingest._snapshot_job(job)}


# ---------------------------------------------------------------------------
# 2. Storyblocks / Browser Downloads Watch-Folder Auto-Ingestor
# ---------------------------------------------------------------------------


def default_downloads_dir() -> Path:
    override = os.environ.get("FILMCRAFT_WATCH_DIR", "").strip()
    if override:
        return Path(override)
    if os.name == "nt":
        try:
            import winreg

            with winreg.OpenKey(winreg.HKEY_CURRENT_USER, r"Software\Microsoft\Windows\CurrentVersion\Explorer\User Shell Folders") as key:
                raw, _ = winreg.QueryValueEx(key, "{374DE290-123F-4565-9164-39C4925E467B}")
                expanded = os.path.expandvars(str(raw))
                if expanded and Path(expanded).is_dir():
                    return Path(expanded)
        except Exception:
            pass
    return Path.home() / "Downloads"


def _scan_watch_once(store: storage_mod.Storage) -> None:
    with _WATCH_LOCK:
        if not _WATCH_STATE["enabled"]:
            return
        folder = Path(_WATCH_STATE["folder"])
        project_id = _WATCH_STATE["project_id"]
        baseline: set[str] = _WATCH_STATE["baseline"]
        pending: dict[str, tuple[int, float]] = _WATCH_STATE["pending_sizes"]
        ingested_keys: set[str] = _WATCH_STATE["ingested_keys"]

    if not folder.is_dir():
        with _WATCH_LOCK:
            _WATCH_STATE["last_error"] = f"监听目录不存在：{folder}"
        return

    ready_files: list[Path] = []
    try:
        for entry in folder.iterdir():
            if not entry.is_file() or entry.name.startswith("."):
                continue
            ext = entry.suffix.lower()
            if ext in TEMP_EXTS or ext not in VIDEO_EXTS:
                continue
            key = entry.name.lower()
            if key in baseline or key in ingested_keys:
                continue
            try:
                st = entry.stat()
            except OSError:
                continue
            if st.st_size < 4096:
                continue
            sig = (st.st_size, round(st.st_mtime, 2))
            prev = pending.get(key)
            if prev == sig:
                ready_files.append(entry)
                pending.pop(key, None)
            else:
                pending[key] = sig
    except OSError as exc:
        with _WATCH_LOCK:
            _WATCH_STATE["last_error"] = str(exc)[:200]
        return

    for file_path in ready_files:
        key = file_path.name.lower()
        with _WATCH_LOCK:
            if key in _WATCH_STATE["ingested_keys"]:
                continue
            _WATCH_STATE["ingested_keys"].add(key)
        try:
            record = store.ingest_local_file(file_path, file_path.name, move=False)
            file_id = record["id"]
            proxy = record.get("proxy") or {}
            deadline = time.monotonic() + 60.0
            while str(proxy.get("status") or "") in {"queued", "running"} and time.monotonic() < deadline:
                time.sleep(0.4)
                proxy = store.get_proxy_status(file_id)
            p_ready = str(proxy.get("status") or "") == "ready"
            item = {
                "watch_id": uuid.uuid4().hex[:10],
                "project_id": project_id,
                "file_id": file_id,
                "name": record["name"],
                "virtual_path": record["path"],
                "file_url": record["url"],
                "bytes": record["bytes"],
                "proxy_path": str(proxy.get("path") or "") if p_ready else "",
                "proxy_url": str(proxy.get("url") or "") if p_ready else "",
                "proxy_bytes": int(proxy.get("bytes") or 0) if p_ready else 0,
                "ingested_at": datetime.now(timezone.utc).isoformat(),
            }
            with _WATCH_LOCK:
                _WATCH_STATE["ingested"].insert(0, item)
                _WATCH_STATE["ingested"] = _WATCH_STATE["ingested"][:32]
                _WATCH_STATE["last_error"] = ""
        except Exception as exc:
            with _WATCH_LOCK:
                _WATCH_STATE["last_error"] = f"自动吸入 {file_path.name} 失败：{exc}"[:220]


def _watch_loop(store: storage_mod.Storage) -> None:
    while True:
        with _WATCH_LOCK:
            active = bool(_WATCH_STATE["enabled"])
        if not active:
            break
        _scan_watch_once(store)
        time.sleep(1.2)


def watch_folder_control(
    store: storage_mod.Storage,
    *,
    action: str = "status",
    project_id: str = "",
    folder: str = "",
) -> dict[str, Any]:
    """Start, stop, or inspect the Storyblocks / Browser Downloads watch-folder auto-ingestor."""
    act = (action or "status").strip().lower()
    pid = (project_id or "").strip()

    if act == "start":
        target_dir = Path(folder.strip()) if folder.strip() else default_downloads_dir()
        if not target_dir.is_dir():
            raise gateway.Failure(f"监听目录不存在：{target_dir}", 400)
        baseline = {p.name.lower() for p in target_dir.iterdir() if p.is_file()}
        with _WATCH_LOCK:
            _WATCH_STATE["enabled"] = True
            _WATCH_STATE["folder"] = str(target_dir.resolve())
            _WATCH_STATE["project_id"] = pid
            _WATCH_STATE["baseline"] = baseline
            _WATCH_STATE["pending_sizes"] = {}
            _WATCH_STATE["last_error"] = ""
            t = _WATCH_STATE.get("thread")
            if t is None or not t.is_alive():
                t = threading.Thread(target=_watch_loop, args=(store,), name="majitv-watch-folder", daemon=True)
                _WATCH_STATE["thread"] = t
                t.start()
    elif act == "stop":
        with _WATCH_LOCK:
            _WATCH_STATE["enabled"] = False
            _WATCH_STATE["pending_sizes"] = {}

    with _WATCH_LOCK:
        shown_folder = _WATCH_STATE["folder"] or str(default_downloads_dir())
        items = [it for it in _WATCH_STATE["ingested"] if not pid or not it["project_id"] or it["project_id"] == pid]
        return {
            "enabled": bool(_WATCH_STATE["enabled"]),
            "folder": shown_folder,
            "project_id": _WATCH_STATE["project_id"],
            "ingested_count": len(items),
            "items": items,
            "last_error": _WATCH_STATE["last_error"],
        }


# ---------------------------------------------------------------------------
# 3. Local Z:\FilmLibrary (8765) Shot Search & 0.5s Server-Local Ingest
# ---------------------------------------------------------------------------


def search_film_library_shots(query: str, *, film_filter: str = "", limit: int = 5) -> dict[str, Any]:
    """Search local Z:\\FilmLibrary (`127.0.0.1:8765/api/search`) for matching 5-second shots."""
    q = (query or "").strip()
    if not q:
        raise gateway.Failure("请输入镜头检索描述。", 400)
    count = max(1, min(12, int(limit or 5)))
    base = source_planner._film_library_url()
    opener = _direct_local_opener()

    def _query_8765(film_param: str, lim: int) -> list[dict[str, Any]]:
        params = urlencode({"q": q[:360], "film": film_param[:240], "limit": str(lim)})
        with opener.open(f"{base}/api/search?{params}", timeout=12) as resp:
            data = json.loads(resp.read().decode("utf-8"))
        return data.get("shots") or []

    try:
        shots: list[dict[str, Any]] = []
        if film_filter.strip():
            shots = _query_8765(film_filter.strip(), count)
        if not shots:
            shots = _query_8765("", count)
    except Exception as exc:
        raise gateway.Failure(f"无法连接本地电影镜头库（{base}）：{exc}", 502) from None

    normalized: list[dict[str, Any]] = []
    for s in shots[:count]:
        if not isinstance(s, dict):
            continue
        shot_id = str(s.get("id") or s.get("shot_id") or "").strip()
        if not shot_id:
            continue
        start_sec = float(s.get("start") or s.get("start_sec") or 0.0)
        end_sec = float(s.get("end") or s.get("end_sec") or start_sec)
        dur = float(s.get("duration") or max(0.0, end_sec - start_sec))
        clip_url = str(s.get("clip_url") or f"/media/{shot_id}/clip.mp4")
        if clip_url.startswith("/"):
            clip_url = f"{base}{clip_url}"
        dl_url = str(s.get("download_url") or f"{base}/media/{shot_id}/clip.mp4?quality=source&download=1")
        if dl_url.startswith("/"):
            dl_url = f"{base}{dl_url}"
        normalized.append(
            {
                "shot_id": shot_id,
                "film": str(s.get("film") or s.get("title") or "").strip(),
                "start_sec": round(start_sec, 2),
                "end_sec": round(end_sec, 2),
                "duration_sec": round(dur, 2),
                "timecode": str(s.get("timecode") or f"{media_downloader.format_duration_tc(start_sec)} - {media_downloader.format_duration_tc(end_sec)}"),
                "description": str(s.get("description") or "").strip(),
                "dialogue": str(s.get("dialogue") or "").strip(),
                "score": round(float(s.get("score") or 0.0), 4),
                "clip_url": clip_url,
                "download_url": dl_url,
            }
        )
    return {"query": q, "film_filter": film_filter, "count": len(normalized), "shots": normalized}


def ingest_library_shot(
    store: storage_mod.Storage,
    *,
    shot_id: str,
    film: str = "",
    timecode: str = "",
) -> dict[str, Any]:
    """Pull a source-quality MP4 shot from local `127.0.0.1:8765` directly into `Storage` (0 browser upload)."""
    sid = re.sub(r"[^A-Za-z0-9._-]+", "", (shot_id or "").strip())
    if not sid:
        raise gateway.Failure("缺少镜头 ID（shot_id）。", 400)

    cache_key = f"fl:{sid}"
    cached = project_media_ingest.lookup_cached_video(store, cache_key)
    if cached:
        proxy = store.ensure_proxy(cached["file_id"])
        p_ready = str(proxy.get("status") or "") == "ready"
        return {
            "shot_id": sid,
            "reused_cache": True,
            "file_id": cached["file_id"],
            "name": cached["name"],
            "virtual_path": cached["path"],
            "file_url": cached["url"],
            "bytes": cached["bytes"],
            "proxy_path": str(proxy.get("path") or "") if p_ready else "",
            "proxy_url": str(proxy.get("url") or "") if p_ready else "",
            "proxy_bytes": int(proxy.get("bytes") or 0) if p_ready else 0,
        }

    base = source_planner._film_library_url()
    clip_endpoint = f"{base}/media/{quote(sid, safe='')}/clip.mp4?quality=source"
    opener = _direct_local_opener()
    stage_dir = Path(tempfile.mkdtemp(prefix=f"majitv-fl-{sid[:12]}-"))
    try:
        safe_film = re.sub(r"[^A-Za-z0-9\u4e00-\u9fff._-]+", "_", (film or "shot").strip()).strip("_")[:48] or "shot"
        safe_tc = re.sub(r"[^0-9_-]+", "_", (timecode or sid[:8]).strip()).strip("_")[:24]
        out_name = f"{safe_film}_{safe_tc}.mp4" if safe_tc else f"{safe_film}_{sid[:8]}.mp4"
        tmp_mp4 = stage_dir / out_name
        try:
            with opener.open(clip_endpoint, timeout=45) as resp:
                with open(tmp_mp4, "wb") as handle:
                    shutil.copyfileobj(resp, handle, length=256 * 1024)
        except Exception as exc:
            raise gateway.Failure(f"从本地镜头库（{base}）切取镜头失败：{exc}", 502) from None

        record = store.ingest_local_file(tmp_mp4, out_name, move=True)
        file_id = record["id"]
        proxy = record.get("proxy") or {}
        deadline = time.monotonic() + 30.0
        while str(proxy.get("status") or "") in {"queued", "running"} and time.monotonic() < deadline:
            time.sleep(0.25)
            proxy = store.get_proxy_status(file_id)
        project_media_ingest.record_cached_video(store, cache_key, record, source_url=clip_endpoint, title=f"{film} {timecode}".strip())
        p_ready = str(proxy.get("status") or "") == "ready"
        return {
            "shot_id": sid,
            "reused_cache": False,
            "file_id": file_id,
            "name": record["name"],
            "virtual_path": record["path"],
            "file_url": record["url"],
            "bytes": record["bytes"],
            "proxy_path": str(proxy.get("path") or "") if p_ready else "",
            "proxy_url": str(proxy.get("url") or "") if p_ready else "",
            "proxy_bytes": int(proxy.get("bytes") or 0) if p_ready else 0,
        }
    finally:
        shutil.rmtree(stage_dir, ignore_errors=True)
