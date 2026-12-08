"""Search and download public videos (YouTube, interviews, talks, official trailers) into FilmLibrary.

Uses `yt-dlp` via the active Python environment (`sys.executable -m yt_dlp`),
automatically respecting Windows system proxy settings, downloading into an isolated
staging folder (`<FilmLibrary>/Data/Downloads/<job_id>`), and atomically moving
completed MP4 + SRT files into `<FilmLibrary>/Films/<Category>/` so FilmLibrary's
`Inbox` picks them up cleanly for automatic shot & ASR indexing.
"""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
from datetime import datetime, timezone
import ipaddress
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import threading
import time
from typing import Any
from urllib.parse import urlparse
from urllib.request import getproxies
import uuid

import gateway

DEFAULT_LIBRARY_ROOT = Path(r"Z:\FilmLibrary")
CATEGORY_FOLDERS = {
    "youtube": "YouTube",
    "interviews": "Interviews",
    "trailers": "Trailers",
    "bilibili": "Bilibili",
    "downloads": "Downloads",
}
VIDEO_EXTS = {".mp4", ".mkv", ".mov", ".webm", ".m4v"}
SUBTITLE_EXTS = {".srt", ".vtt"}
WINDOWLESS = getattr(subprocess, "CREATE_NO_WINDOW", 0)
PERCENT_RE = re.compile(r"(\d+(?:\.\d+)?)%")

_JOBS_LOCK = threading.Lock()
_JOBS: dict[str, dict[str, Any]] = {}
_JOB_ORDER: list[str] = []
_EXECUTOR = ThreadPoolExecutor(max_workers=2, thread_name_prefix="majitv-ytdlp")


def library_root() -> Path:
    raw = os.environ.get("FILMCRAFT_FILM_LIBRARY_ROOT", "").strip()
    if raw:
        return Path(raw).resolve()
    films_raw = os.environ.get("FILMCRAFT_FILM_LIBRARY_DIR", "").strip()
    if films_raw:
        p = Path(films_raw).resolve()
        return p.parent if p.name.lower() == "films" else p
    return DEFAULT_LIBRARY_ROOT


def films_dir() -> Path:
    raw = os.environ.get("FILMCRAFT_FILM_LIBRARY_DIR", "").strip()
    if raw:
        return Path(raw).resolve()
    return library_root() / "Films"


def detect_proxy() -> str:
    for key in ("FILMCRAFT_YTDLP_PROXY", "HTTPS_PROXY", "HTTP_PROXY", "https_proxy", "http_proxy"):
        val = os.environ.get(key, "").strip()
        if val:
            return val if "://" in val else f"http://{val}"
    proxies = getproxies()
    for scheme in ("https", "http"):
        val = (proxies.get(scheme) or "").strip()
        if val:
            return val if "://" in val else f"http://{val}"
    return ""


COOKIE_ATTR_NAMES = {"path", "domain", "expires", "max-age", "samesite", "secure", "httponly", "priority", "partitioned"}
COOKIE_FUTURE_EXPIRY = 2147483647


def default_cookies_path() -> Path:
    return library_root() / "Data" / "cookies.txt"


def _sanitize_cookie_token(value: str) -> str:
    return value.replace("\t", "").replace("\r", "").replace("\n", "").strip()


def _count_netscape_entries(text: str) -> int:
    count = 0
    for raw_line in text.splitlines():
        line = raw_line.strip()
        if not line:
            continue
        if line.startswith("#") and not line.startswith("#HttpOnly_"):
            continue
        if len(line.split("\t")) == 7:
            count += 1
    return count


def parse_and_normalize_cookies(raw_text: str) -> tuple[str, int, str]:
    """Parse pasted YouTube cookies (Netscape txt, DevTools Cookie header, or JSON array) into Netscape format."""
    text = (raw_text or "").lstrip("\ufeff").strip()
    if not text:
        raise gateway.Failure("请先粘贴浏览器 Cookie 内容后再保存。", 400)
    if len(text) > 512 * 1024:
        raise gateway.Failure("Cookie 文本过大（上限 512 KB），请只粘贴 YouTube 相关 Cookie。", 400)

    # Format 1: JSON cookie array (e.g. Cookie-Editor / EditThisCookie export)
    if text.startswith("["):
        try:
            parsed = json.loads(text)
        except json.JSONDecodeError:
            parsed = None
        if isinstance(parsed, list):
            lines = ["# Netscape HTTP Cookie File", "# Saved via FilmCraft MAJI TV"]
            count = 0
            for item in parsed:
                if not isinstance(item, dict):
                    continue
                name = _sanitize_cookie_token(str(item.get("name") or ""))
                val = _sanitize_cookie_token(str(item.get("value") or ""))
                if not name:
                    continue
                domain = _sanitize_cookie_token(str(item.get("domain") or ".youtube.com")) or ".youtube.com"
                include_sub = "TRUE" if domain.startswith(".") else "FALSE"
                path = _sanitize_cookie_token(str(item.get("path") or "/")) or "/"
                secure = "TRUE" if item.get("secure", True) else "FALSE"
                exp_raw = item.get("expirationDate", COOKIE_FUTURE_EXPIRY)
                try:
                    exp = int(float(exp_raw))
                    if exp <= 0:
                        exp = COOKIE_FUTURE_EXPIRY
                except (TypeError, ValueError):
                    exp = COOKIE_FUTURE_EXPIRY
                lines.append(f"{domain}\t{include_sub}\t{path}\t{secure}\t{exp}\t{name}\t{val}")
                count += 1
            if count > 0:
                return "\n".join(lines) + "\n", count, "json"

    # Format 2: Netscape cookies.txt (7 tab-separated columns per line)
    netscape_lines = ["# Netscape HTTP Cookie File"]
    netscape_count = 0
    for raw_line in text.splitlines():
        line = raw_line.strip()
        if not line:
            continue
        if line.startswith("#") and not line.startswith("#HttpOnly_"):
            continue
        cols = line.split("\t")
        if len(cols) == 7 and cols[0] and cols[5]:
            netscape_lines.append("\t".join(_sanitize_cookie_token(c) for c in cols))
            netscape_count += 1
    if netscape_count > 0:
        return "\n".join(netscape_lines) + "\n", netscape_count, "netscape"

    # Format 3: Raw browser DevTools Cookie header (`Cookie: name=value; name2=value2`)
    cleaned = re.sub(r"^\s*cookie\s*:\s*", "", text, flags=re.IGNORECASE)
    header_lines = ["# Netscape HTTP Cookie File", "# Converted from browser Cookie header via FilmCraft MAJI TV"]
    header_count = 0
    seen_names: set[str] = set()
    for part in re.split(r"[;\r\n]+", cleaned):
        segment = part.strip()
        if not segment or "=" not in segment:
            continue
        name, val = segment.split("=", 1)
        name = _sanitize_cookie_token(name)
        val = _sanitize_cookie_token(val)
        if not name or name.lower() in COOKIE_ATTR_NAMES or name in seen_names:
            continue
        if any(ch.isspace() for ch in name):
            continue
        seen_names.add(name)
        header_lines.append(f".youtube.com\tTRUE\t/\tTRUE\t{COOKIE_FUTURE_EXPIRY}\t{name}\t{val}")
        header_count += 1
    if header_count > 0:
        return "\n".join(header_lines) + "\n", header_count, "header"

    raise gateway.Failure(
        "未识别到有效的 Cookie 内容：请粘贴浏览器 F12 请求头中的 Cookie 字符串、Netscape cookies.txt 或 Cookie-Editor JSON。",
        400,
    )


def get_cookies_status() -> dict[str, Any]:
    """Return sanitized YouTube cookie configuration status (never echoes raw cookie values)."""
    file_override = os.environ.get("FILMCRAFT_YTDLP_COOKIES_FILE", "").strip()
    if file_override:
        p = Path(file_override)
        if p.is_file() and p.stat().st_size > 0:
            st = p.stat()
            cnt = _count_netscape_entries(p.read_text(encoding="utf-8", errors="replace"))
            return {"configured": True, "entry_count": cnt, "source": "env", "updated_at": int(st.st_mtime)}
    saved = default_cookies_path()
    if saved.is_file() and saved.stat().st_size > 0:
        st = saved.stat()
        cnt = _count_netscape_entries(saved.read_text(encoding="utf-8", errors="replace"))
        return {"configured": True, "entry_count": cnt, "source": "saved", "updated_at": int(st.st_mtime)}
    browser = os.environ.get("FILMCRAFT_YTDLP_COOKIES_BROWSER", "").strip()
    if browser and re.fullmatch(r"[A-Za-z0-9_.:-]+", browser):
        return {"configured": True, "entry_count": 0, "source": "browser", "updated_at": 0}
    return {"configured": False, "entry_count": 0, "source": "none", "updated_at": 0}


def save_cookies(raw_text: str) -> dict[str, Any]:
    normalized, count, detected_fmt = parse_and_normalize_cookies(raw_text)
    target = default_cookies_path()
    target.parent.mkdir(parents=True, exist_ok=True)
    tmp = target.with_suffix(".txt.tmp")
    tmp.write_text(normalized, encoding="utf-8")
    if os.name != "nt":
        try:
            os.chmod(tmp, 0o600)
        except OSError:
            pass
    os.replace(tmp, target)
    status = get_cookies_status()
    status["entry_count"] = count
    status["format"] = detected_fmt
    return status


def clear_cookies() -> dict[str, Any]:
    target = default_cookies_path()
    try:
        target.unlink(missing_ok=True)
    except OSError as exc:
        raise gateway.Failure(f"清空 Cookie 失败：{exc}", 500) from None
    return get_cookies_status()


def cookies_args() -> list[str]:
    file_override = os.environ.get("FILMCRAFT_YTDLP_COOKIES_FILE", "").strip()
    if file_override:
        p = Path(file_override)
        if p.is_file() and p.stat().st_size > 0:
            return ["--cookies", str(p)]
    default_cookies = default_cookies_path()
    if default_cookies.is_file() and default_cookies.stat().st_size > 0:
        return ["--cookies", str(default_cookies)]
    browser = os.environ.get("FILMCRAFT_YTDLP_COOKIES_BROWSER", "").strip()
    if browser and re.fullmatch(r"[A-Za-z0-9_.:-]+", browser):
        return ["--cookies-from-browser", browser]
    return []


def cookies_args_isolated(stage_dir: Path) -> list[str]:
    """Return `--cookies` pointing to a per-job copy so yt-dlp never overwrites the saved cookies.txt."""
    args = cookies_args()
    if len(args) == 2 and args[0] == "--cookies":
        src = Path(args[1])
        if src.is_file():
            stage_dir.mkdir(parents=True, exist_ok=True)
            copy_path = stage_dir / ".cookies_runtime.txt"
            try:
                shutil.copy2(src, copy_path)
                return ["--cookies", str(copy_path)]
            except OSError:
                return args
    return args


def format_duration_tc(seconds: Any) -> str:
    try:
        total = max(0, int(round(float(seconds))))
    except (TypeError, ValueError):
        return ""
    if total <= 0:
        return ""
    hours, rem = divmod(total, 3600)
    minutes, secs = divmod(rem, 60)
    if hours > 0:
        return f"{hours:d}:{minutes:02d}:{secs:02d}"
    return f"{minutes:02d}:{secs:02d}"


def validate_public_video_url(raw_url: str) -> str:
    url = (raw_url or "").strip()
    if not url or len(url) > 1024 or url.startswith("-"):
        raise gateway.Failure("请提供有效的公开视频链接（http:// 或 https://）。", 400)
    parsed = urlparse(url)
    if parsed.scheme not in {"http", "https"} or not parsed.hostname:
        raise gateway.Failure("仅支持 http:// 或 https:// 公开视频链接。", 400)
    host = parsed.hostname.lower().strip(".")
    if host in {"localhost", "0.0.0.0"} or host.endswith(".local"):
        raise gateway.Failure("不允许下载本机或内网地址。", 400)
    try:
        ip = ipaddress.ip_address(host)
        if not ip.is_global:
            raise gateway.Failure("不允许下载本机或私网 IP 地址。", 400)
    except ValueError:
        pass
    return url


def infer_category(url: str, requested: str = "") -> str:
    key = (requested or "").strip().lower()
    if key in CATEGORY_FOLDERS:
        return key
    host = (urlparse(url).hostname or "").lower()
    if "bilibili.com" in host or "b23.tv" in host:
        return "bilibili"
    if "youtube.com" in host or "youtu.be" in host:
        return "youtube"
    return "downloads"


def _ytdlp_base_cmd() -> list[str]:
    cmd = [sys.executable, "-m", "yt_dlp", "--no-warnings", "--remote-components", "ejs:github"]
    proxy = detect_proxy()
    if proxy:
        cmd.extend(["--proxy", proxy])
    if shutil.which("node"):
        cmd.extend(["--js-runtimes", "node"])
    return cmd


def search_videos(query: str, limit: int = 5) -> dict[str, Any]:
    q = (query or "").strip()
    if not q or len(q) > 240:
        raise gateway.Failure("请输入 1～240 字的视频搜索关键词。", 400)
    count = max(1, min(8, int(limit or 5)))

    cmd = [
        *_ytdlp_base_cmd(),
        "--flat-playlist",
        "--dump-single-json",
        f"ytsearch{count}:{q}",
    ]
    try:
        proc = subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            creationflags=WINDOWLESS,
            timeout=35,
        )
    except subprocess.TimeoutExpired:
        raise gateway.Failure("搜索 YouTube 候选视频超时，请检查本机网络或代理设置后重试。", 504) from None
    except OSError as exc:
        raise gateway.Failure(f"无法调用 yt-dlp：{exc}", 503) from None

    if proc.returncode != 0:
        detail = (proc.stderr or proc.stdout or "").strip().splitlines()
        msg = detail[-1] if detail else f"exit {proc.returncode}"
        raise gateway.Failure(f"视频搜索失败：{msg[:240]}", 502)

    try:
        data = json.loads(proc.stdout)
    except json.JSONDecodeError:
        raise gateway.Failure("yt-dlp 返回了无效的搜索结果。", 502) from None

    results: list[dict[str, Any]] = []
    for entry in data.get("entries") or []:
        if not isinstance(entry, dict):
            continue
        vid = str(entry.get("id") or "").strip()
        url = str(entry.get("webpage_url") or entry.get("url") or "").strip()
        if not url and vid:
            url = f"https://www.youtube.com/watch?v={vid}"
        elif url and not url.startswith(("http://", "https://")) and vid:
            url = f"https://www.youtube.com/watch?v={vid}"
        title = str(entry.get("title") or "").strip()
        if not url or not title:
            continue
        dur = entry.get("duration")
        results.append({
            "id": vid,
            "title": title,
            "channel": str(entry.get("channel") or entry.get("uploader") or "").strip(),
            "duration_sec": int(round(float(dur))) if isinstance(dur, (int, float)) else 0,
            "duration_tc": format_duration_tc(dur),
            "view_count": int(entry["view_count"]) if isinstance(entry.get("view_count"), (int, float)) else 0,
            "url": url,
            "source": "youtube",
        })

    return {
        "query": q,
        "count": len(results),
        "results": results,
        "cookies_configured": bool(cookies_args()),
    }


def _snapshot_job(job: dict[str, Any]) -> dict[str, Any]:
    return {
        "job_id": job["job_id"],
        "url": job["url"],
        "title": job["title"],
        "category": job["category"],
        "folder": job["folder"],
        "status": job["status"],
        "percent": round(float(job["percent"]), 1),
        "speed": job["speed"],
        "eta": job["eta"],
        "saved_path": job["saved_path"],
        "error": job["error"],
        "created_at": job["created_at"],
    }


def list_downloads() -> dict[str, Any]:
    with _JOBS_LOCK:
        jobs = [_snapshot_job(_JOBS[jid]) for jid in reversed(_JOB_ORDER) if jid in _JOBS]
    has_active = any(j["status"] in {"queued", "downloading", "moving"} for j in jobs)
    ck = get_cookies_status()
    return {
        "jobs": jobs,
        "has_active": has_active,
        "films_dir": str(films_dir()),
        "cookies_configured": ck["configured"],
        "cookies_count": ck["entry_count"],
    }


def _friendly_download_error(stderr_lines: list[str], returncode: int) -> str:
    joined = "\n".join(stderr_lines)
    lower = joined.lower()
    if "cookies are no longer valid" in lower or "have likely been rotated" in lower:
        return (
            "当前保存的 YouTube Cookie 已被 YouTube 轮换失效：请打开浏览器无痕/隐私窗口登录 YouTube 后复制新 Cookie，"
            "点击下方「配置 YouTube Cookie」保存并重试。"
        )
    if "sign in to confirm you" in lower or "confirm you're not a bot" in lower or "confirm you’re not a bot" in lower:
        return (
            "YouTube 代理出口触发账号登录验证：请点击下方「配置 YouTube Cookie」"
            "粘贴浏览器 Cookie 保存后重试（建议从无痕窗口登录 YouTube 导出以免被浏览器自动轮换失效）。"
        )
    if "requested format is not available" in lower or "only images are available" in lower:
        return (
            "YouTube 未返回可下载的视频流（常见原因是当前 Cookie 已失效或该节点受限）："
            "请点击下方「配置 YouTube Cookie」更新 Cookie 后重试，或通过「选候选」换一条视频。"
        )
    if "unable to download webpage" in lower or "timed out" in lower or "proxyerror" in lower:
        return "下载网络连接失败或超时，请检查本机代理连接状态后重试。"
    for line in reversed(stderr_lines):
        clean = line.strip()
        if clean.startswith("ERROR:"):
            return clean[:260]
    return f"yt-dlp 下载失败（退出码 {returncode}）。"


def _unique_target(dest_dir: Path, filename: str) -> Path:
    candidate = dest_dir / filename
    if not candidate.exists():
        return candidate
    stem = candidate.stem
    suffix = candidate.suffix
    for idx in range(2, 100):
        alt = dest_dir / f"{stem}_{idx}{suffix}"
        if not alt.exists():
            return alt
    return dest_dir / f"{stem}_{uuid.uuid4().hex[:6]}{suffix}"


def _move_downloaded_files(stage_dir: Path, dest_dir: Path) -> Path:
    dest_dir.mkdir(parents=True, exist_ok=True)
    files = [p for p in stage_dir.iterdir() if p.is_file() and not p.name.endswith((".part", ".ytdl", ".tmp"))]
    videos = [p for p in files if p.suffix.lower() in VIDEO_EXTS]
    if not videos:
        raise RuntimeError("下载完成后未找到可用的 MP4/视频文件。")
    primary = max(videos, key=lambda p: p.stat().st_size)
    target_video = _unique_target(dest_dir, primary.name)
    shutil.move(str(primary), str(target_video))

    # Move matching subtitles alongside the video using the same base stem so FilmLibrary picks them up.
    primary_stem = primary.stem
    for sub in files:
        if sub == primary or sub.suffix.lower() not in SUBTITLE_EXTS:
            continue
        suffix_tail = sub.name[len(primary_stem):] if sub.name.startswith(primary_stem) else sub.suffix
        target_sub = dest_dir / (target_video.stem + suffix_tail)
        try:
            shutil.move(str(sub), str(target_sub))
        except OSError:
            pass
    return target_video


def _run_download_job(job_id: str) -> None:
    with _JOBS_LOCK:
        job = _JOBS.get(job_id)
        if not job:
            return
        url = job["url"]
        folder = job["folder"]
        job["status"] = "downloading"

    root = library_root()
    films_root = films_dir()
    dest_dir = (films_root / folder).resolve()
    if not dest_dir.is_relative_to(films_root.resolve()):
        with _JOBS_LOCK:
            job["status"] = "failed"
            job["error"] = "目标目录越界，已拒绝写入。"
        return

    stage_dir = (root / "Data" / "Downloads" / job_id).resolve()
    stage_dir.mkdir(parents=True, exist_ok=True)

    cmd = [
        *_ytdlp_base_cmd(),
        "--newline",
        "--no-playlist",
        "--progress-template",
        "download:PROGRESS|%(progress._percent_str)s|%(progress._speed_str)s|%(progress._eta_str)s",
        "-f",
        "bv*[height<=2160]+ba/b[height<=2160]/bv*+ba/b",
        "-S",
        "res:2160,ext:mp4:m4a,vcodec:h264",
        "--merge-output-format",
        "mp4",
        "--remux-video",
        "mp4",
        "--write-subs",
        "--write-auto-subs",
        "--sub-langs",
        "zh.*,en.*",
        "--convert-subs",
        "srt",
        "--restrict-filenames",
        "--trim-filenames",
        "100",
        "-o",
        str(stage_dir / "%(title).90s_[%(id)s].%(ext)s"),
        *cookies_args_isolated(stage_dir),
        "--",
        url,
    ]

    stderr_lines: list[str] = []
    try:
        proc = subprocess.Popen(
            cmd,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            text=True,
            encoding="utf-8",
            errors="replace",
            creationflags=WINDOWLESS,
        )
        assert proc.stdout is not None
        for raw_line in proc.stdout:
            line = raw_line.strip()
            if not line:
                continue
            if line.startswith("PROGRESS|"):
                parts = line.split("|")
                pct_raw = parts[1].strip() if len(parts) > 1 else ""
                speed_raw = parts[2].strip() if len(parts) > 2 else ""
                eta_raw = parts[3].strip() if len(parts) > 3 else ""
                m = PERCENT_RE.search(pct_raw)
                with _JOBS_LOCK:
                    if m:
                        job["percent"] = max(job["percent"], min(99.0, float(m.group(1))))
                    if speed_raw and speed_raw.upper() != "N/A":
                        job["speed"] = speed_raw
                    if eta_raw and eta_raw.upper() != "N/A":
                        job["eta"] = eta_raw
            else:
                stderr_lines.append(line)
                if len(stderr_lines) > 60:
                    stderr_lines = stderr_lines[-60:]
        returncode = proc.wait(timeout=3600)
        if returncode != 0:
            err = _friendly_download_error(stderr_lines, returncode)
            with _JOBS_LOCK:
                job["status"] = "failed"
                job["error"] = err
            return

        with _JOBS_LOCK:
            job["status"] = "moving"
            job["percent"] = 99.5
        final_path = _move_downloaded_files(stage_dir, dest_dir)
        with _JOBS_LOCK:
            job["status"] = "done"
            job["percent"] = 100.0
            job["speed"] = ""
            job["eta"] = ""
            job["saved_path"] = str(final_path)
    except Exception as exc:
        with _JOBS_LOCK:
            job["status"] = "failed"
            job["error"] = str(exc)[:260]
    finally:
        shutil.rmtree(stage_dir, ignore_errors=True)


def enqueue_download(url: str, title: str = "", category: str = "") -> dict[str, Any]:
    clean_url = validate_public_video_url(url)
    cat = infer_category(clean_url, category)
    folder = CATEGORY_FOLDERS[cat]
    display_title = (title or "").strip()[:140] or clean_url

    with _JOBS_LOCK:
        for existing_id in reversed(_JOB_ORDER):
            existing = _JOBS.get(existing_id)
            if existing and existing["url"] == clean_url and existing["status"] in {"queued", "downloading", "moving"}:
                return {"job": _snapshot_job(existing), "deduplicated": True}

        job_id = f"{datetime.now(timezone.utc).strftime('%Y%m%d-%H%M%S')}-{uuid.uuid4().hex[:6]}"
        job = {
            "job_id": job_id,
            "url": clean_url,
            "title": display_title,
            "category": cat,
            "folder": folder,
            "status": "queued",
            "percent": 0.0,
            "speed": "",
            "eta": "",
            "saved_path": "",
            "error": "",
            "created_at": int(time.time()),
        }
        _JOBS[job_id] = job
        _JOB_ORDER.append(job_id)
        while len(_JOB_ORDER) > 40:
            oldest = _JOB_ORDER.pop(0)
            if oldest in _JOBS and _JOBS[oldest]["status"] in {"done", "failed"}:
                _JOBS.pop(oldest, None)

    _EXECUTOR.submit(_run_download_job, job_id)
    return {"job": _snapshot_job(job), "deduplicated": False}
