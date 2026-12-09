"""OpenList (115 / Quark / qBittorrent) + `torrent-search` MCP bridge for FilmCraft MAJI TV.

Closes the full Movie & Documentary sourcing loop without leaving FilmCraft:
1. Structured 0-token magnet search via local `torrent-search` MCP (`search_torrents` + `get_torrent`).
2. Local OpenList (`http://127.0.0.1:5244`) authentication, mount discovery, and 1-click offline download
   submission (`/api/fs/add_offline_download`).
3. Cloud directory browsing (`/api/fs/list`) and background direct-stream pull into either:
   - `Z:\\FilmLibrary\\Films\\` (for automatic 5-second shot indexing on `127.0.0.1:8765`), or
   - Active FilmCraft project (`Storage` + 720p proxy + auto-import into Media Bin).
"""

from __future__ import annotations

import ast
from concurrent.futures import ThreadPoolExecutor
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
from urllib.parse import quote
from urllib.request import ProxyHandler, Request, build_opener, urlopen
import uuid

import agent_mcp_bridge
import gateway
import media_downloader
import media_integrations
import project_media_ingest
import storage as storage_mod

DEFAULT_OPENLIST_URL = "http://127.0.0.1:5244"
OPENLIST_UA = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36"
VIDEO_EXTS = {".mp4", ".mkv", ".mov", ".m4v", ".webm", ".ts", ".avi"}
MAGNET_RE = re.compile(r"magnet:\?[^\s'\"<>]+", re.IGNORECASE)
MAX_PULL_BYTES = 25 * 1024 * 1024 * 1024  # 25 GiB safety cap for 4K remux / movies

_CFG_LOCK = threading.Lock()
_PULL_LOCK = threading.Lock()
_PULL_JOBS: dict[str, dict[str, Any]] = {}
_PULL_ORDER: list[str] = []
_PULL_POOL = ThreadPoolExecutor(max_workers=2, thread_name_prefix="majitv-openlist")


def _local_opener():
    return build_opener(ProxyHandler({}))


def _config_path(store: storage_mod.Storage) -> Path:
    return store.projects_root / "_openlist_config.json"


def _load_raw_config(store: storage_mod.Storage) -> dict[str, Any]:
    path = _config_path(store)
    base: dict[str, Any] = {
        "url": os.environ.get("FILMCRAFT_OPENLIST_URL", DEFAULT_OPENLIST_URL).strip().rstrip("/") or DEFAULT_OPENLIST_URL,
        "username": "",
        "password": "",
        "token": "",
        "target_path": "/",
        "tool": "",
    }
    with _CFG_LOCK:
        if path.is_file():
            try:
                loaded = json.loads(path.read_text(encoding="utf-8"))
                if isinstance(loaded, dict):
                    for k in ("url", "username", "password", "token", "target_path", "tool"):
                        if isinstance(loaded.get(k), str):
                            base[k] = loaded[k]
            except (OSError, json.JSONDecodeError):
                pass
    base["url"] = (base["url"].strip().rstrip("/") or DEFAULT_OPENLIST_URL)
    if not base["target_path"].startswith("/"):
        base["target_path"] = "/" + base["target_path"]
    return base


def _save_raw_config(store: storage_mod.Storage, cfg: dict[str, Any]) -> None:
    path = _config_path(store)
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(".tmp")
    with _CFG_LOCK:
        tmp.write_text(json.dumps(cfg, ensure_ascii=False, indent=2), encoding="utf-8")
        os.replace(tmp, path)


def _sanitized_config(cfg: dict[str, Any]) -> dict[str, Any]:
    """Never echo OpenList password or JWT token back to the browser."""
    return {
        "url": cfg["url"],
        "username": cfg["username"],
        "target_path": cfg["target_path"],
        "tool": cfg["tool"],
        "has_credentials": bool(cfg.get("token") or (cfg.get("username") and cfg.get("password"))),
    }


def _openlist_json(
    base_url: str,
    endpoint: str,
    *,
    method: str = "GET",
    body: dict[str, Any] | None = None,
    token: str = "",
    timeout: float = 12.0,
) -> dict[str, Any]:
    url = f"{base_url.rstrip('/')}{endpoint}"
    headers = {"Accept": "application/json", "User-Agent": OPENLIST_UA}
    data: bytes | None = None
    if body is not None:
        headers["Content-Type"] = "application/json"
        data = json.dumps(body, ensure_ascii=False).encode("utf-8")
    if token:
        headers["Authorization"] = token
    req = Request(url, data=data, headers=headers, method=method)
    opener = _local_opener()
    try:
        with opener.open(req, timeout=timeout) as resp:
            raw = resp.read().decode("utf-8", errors="replace")
    except HTTPError as exc:
        raw = exc.read().decode("utf-8", errors="replace") if exc.fp else str(exc)
        try:
            parsed = json.loads(raw)
            if isinstance(parsed, dict):
                return parsed
        except json.JSONDecodeError:
            pass
        raise gateway.Failure(f"OpenList HTTP {exc.code}：{raw[:180]}", 502) from None
    except (URLError, OSError) as exc:
        raise gateway.Failure(f"无法连接本地 OpenList（{base_url}）：{exc}", 502) from None
    try:
        parsed = json.loads(raw)
        if not isinstance(parsed, dict):
            raise ValueError("not a JSON object")
        return parsed
    except (ValueError, json.JSONDecodeError) as exc:
        raise gateway.Failure(f"OpenList 返回格式无效：{exc}", 502) from None


def _ensure_token(store: storage_mod.Storage, cfg: dict[str, Any], *, force_refresh: bool = False) -> str:
    token = (cfg.get("token") or "").strip()
    if token and not force_refresh:
        return token
    username = (cfg.get("username") or "").strip()
    password = cfg.get("password") or ""
    if not username or not password:
        if token:
            return token
        raise gateway.Failure("请先在「OpenList 设置」填入管理员账号密码（或 API Token）再执行离线下载。", 401)
    resp = _openlist_json(cfg["url"], "/api/auth/login", method="POST", body={"username": username, "password": password})
    if int(resp.get("code") or 0) != 200 or not isinstance(resp.get("data"), dict) or not resp["data"].get("token"):
        msg = str(resp.get("message") or "登录失败")
        raise gateway.Failure(f"OpenList 登录失败：{msg}", 401)
    new_token = str(resp["data"]["token"]).strip()
    cfg["token"] = new_token
    _save_raw_config(store, cfg)
    return new_token


def _openlist_authed(
    store: storage_mod.Storage,
    cfg: dict[str, Any],
    endpoint: str,
    *,
    method: str = "POST",
    body: dict[str, Any] | None = None,
    timeout: float = 15.0,
) -> dict[str, Any]:
    token = _ensure_token(store, cfg, force_refresh=False)
    resp = _openlist_json(cfg["url"], endpoint, method=method, body=body, token=token, timeout=timeout)
    if int(resp.get("code") or 0) == 401 and cfg.get("username") and cfg.get("password"):
        token = _ensure_token(store, cfg, force_refresh=True)
        resp = _openlist_json(cfg["url"], endpoint, method=method, body=body, token=token, timeout=timeout)
    return resp


def _validate_openlist_url(raw: str) -> str:
    clean = (raw or "").strip().rstrip("/")
    if not clean:
        return DEFAULT_OPENLIST_URL
    if not clean.startswith(("http://", "https://")):
        raise gateway.Failure("OpenList 地址必须以 http:// 或 https:// 开头。", 400)
    return clean


def save_openlist_config(
    store: storage_mod.Storage,
    *,
    url: str = "",
    username: str = "",
    password: str = "",
    token: str = "",
    target_path: str = "",
    tool: str = "",
) -> dict[str, Any]:
    cfg = _load_raw_config(store)
    if url.strip():
        cfg["url"] = _validate_openlist_url(url)
    if username.strip():
        cfg["username"] = username.strip()
    if password:
        cfg["password"] = password
        cfg["token"] = ""
    if token.strip():
        cfg["token"] = token.strip()
    if target_path.strip():
        tp = target_path.strip()
        cfg["target_path"] = tp if tp.startswith("/") else "/" + tp
    if tool is not None:
        cfg["tool"] = tool.strip()

    # Verify credentials immediately when provided so users get instant feedback
    if password or token.strip():
        _ensure_token(store, cfg, force_refresh=bool(password))
    _save_raw_config(store, cfg)
    return get_openlist_status(store)


def _pick_offline_tool(tools: list[str], preferred: str, target_path: str) -> str:
    if preferred and preferred in tools:
        return preferred
    low_path = (target_path or "").lower()
    if "115" in low_path:
        for t in tools:
            if "115" in t.lower():
                return t
    if "quark" in low_path or "夸克" in low_path:
        for t in tools:
            if "quark" in t.lower() or "夸克" in t.lower():
                return t
    # Prefer cloud / torrent-capable tools over SimpleHttp
    for kw in ("115", "quark", "夸克", "pikpak", "qbittorrent", "aria2", "transmission"):
        for t in tools:
            if kw in t.lower():
                return t
    return tools[0] if tools else "SimpleHttp"


def get_openlist_status(store: storage_mod.Storage) -> dict[str, Any]:
    cfg = _load_raw_config(store)
    out: dict[str, Any] = {
        "online": False,
        "version": "",
        "site_title": "OpenList",
        "authenticated": False,
        "auth_error": "",
        "tools": [],
        "recommended_tool": "",
        "mounts": [],
        "offline_tasks": [],
        "pull_jobs": list_openlist_pull_jobs()["jobs"],
        "config": _sanitized_config(cfg),
    }

    try:
        pub = _openlist_json(cfg["url"], "/api/public/settings", method="GET", timeout=4.0)
        if int(pub.get("code") or 0) == 200 and isinstance(pub.get("data"), dict):
            out["online"] = True
            out["version"] = str(pub["data"].get("version") or "").split("(")[0].strip()
            out["site_title"] = str(pub["data"].get("site_title") or "OpenList")
    except gateway.Failure as exc:
        out["auth_error"] = exc.message
        return out

    try:
        tools_resp = _openlist_json(cfg["url"], "/api/public/offline_download_tools", method="GET", timeout=4.0)
        if int(tools_resp.get("code") or 0) == 200 and isinstance(tools_resp.get("data"), list):
            out["tools"] = [str(t) for t in tools_resp["data"] if str(t).strip()]
    except gateway.Failure:
        pass
    out["recommended_tool"] = _pick_offline_tool(out["tools"], cfg["tool"], cfg["target_path"])

    if not out["config"]["has_credentials"]:
        return out

    try:
        root_list = _openlist_authed(store, cfg, "/api/fs/list", method="POST", body={"path": "/", "page": 1, "per_page": 50}, timeout=6.0)
        if int(root_list.get("code") or 0) == 200:
            out["authenticated"] = True
            content = (root_list.get("data") or {}).get("content") or []
            mounts = [f"/{entry['name']}" for entry in content if isinstance(entry, dict) and entry.get("is_dir") and entry.get("name")]
            out["mounts"] = mounts
            if cfg["target_path"] == "/" and mounts:
                preferred_mount = next((m for m in mounts if "115" in m.lower() or "quark" in m.lower() or "夸克" in m.lower()), mounts[0])
                cfg["target_path"] = preferred_mount
                _save_raw_config(store, cfg)
                out["config"] = _sanitized_config(cfg)
                out["recommended_tool"] = _pick_offline_tool(out["tools"], cfg["tool"], cfg["target_path"])
        else:
            out["auth_error"] = str(root_list.get("message") or "OpenList 鉴权失败")
    except gateway.Failure as exc:
        out["auth_error"] = exc.message

    if out["authenticated"]:
        tasks: list[dict[str, Any]] = []
        for sub in ("undone", "done"):
            try:
                tr = _openlist_authed(store, cfg, f"/api/admin/task/offline_download/{sub}", method="GET", timeout=5.0)
                if int(tr.get("code") or 0) == 200 and isinstance(tr.get("data"), list):
                    for tk in tr["data"][:8]:
                        if isinstance(tk, dict):
                            tasks.append(
                                {
                                    "id": str(tk.get("id") or ""),
                                    "name": str(tk.get("name") or "")[:140],
                                    "state": str(tk.get("state") or sub),
                                    "status": str(tk.get("status") or ""),
                                    "progress": round(float(tk.get("progress") or (100.0 if sub == "done" else 0.0)), 1),
                                    "error": _parse_openlist_error(str(tk.get("error") or ""))[1],
                                }
                            )
            except gateway.Failure:
                pass
        out["offline_tasks"] = tasks[:12]
    return out


# ---------------------------------------------------------------------------
# 1. Structured 0-token Torrent Search via `torrent-search` MCP
# ---------------------------------------------------------------------------


def parse_torrent_search_text(raw_text: str, limit: int = 6) -> list[dict[str, Any]]:
    """Parse structured torrent entries returned by `torrent-search` MCP `search_torrents`."""
    items: list[dict[str, Any]] = []
    seen_ids: set[str] = set()
    for raw_line in (raw_text or "").splitlines():
        line = raw_line.strip()
        if not (line.startswith("{") and line.endswith("}")):
            continue
        parsed: Any = None
        try:
            parsed = json.loads(line)
        except json.JSONDecodeError:
            try:
                parsed = ast.literal_eval(line)
            except (ValueError, SyntaxError):
                continue
        if not isinstance(parsed, dict):
            continue
        tid = str(parsed.get("id") or "").strip()
        filename = str(parsed.get("filename") or parsed.get("name") or parsed.get("title") or "").strip()
        if not tid or not filename or tid in seen_ids:
            continue
        seen_ids.add(tid)
        try:
            seeders = int(parsed.get("seeders") or 0)
        except (TypeError, ValueError):
            seeders = 0
        try:
            leechers = int(parsed.get("leechers") or 0)
        except (TypeError, ValueError):
            leechers = 0
        items.append(
            {
                "id": tid,
                "filename": filename[:180],
                "size": str(parsed.get("size") or "").strip(),
                "seeders": seeders,
                "leechers": leechers,
                "source": str(parsed.get("source") or "").strip(),
                "date": str(parsed.get("date") or "")[:10],
            }
        )

    def _parse_size_gb(raw: str) -> float:
        m = re.search(r"(\d+(?:\.\d+)?)\s*(tib|tb|gib|gb|mib|mb)", (raw or "").lower())
        if not m:
            return 3.0
        val = float(m.group(1))
        unit = m.group(2)
        if unit in {"tib", "tb"}:
            return val * 1024.0
        if unit in {"mib", "mb"}:
            return val / 1024.0
        return val

    def _rank(entry: dict[str, Any]) -> tuple[int, int, int, int]:
        low = entry["filename"].lower()
        gb = _parse_size_gb(entry["size"])
        # Prefer 1080p reasonable-size (0.4..8 GB) MP4/H264/H265 for fast 115 download + proxy
        res_score = 3 if "1080p" in low else (2 if ("2160p" in low or "4k" in low) else (1 if "720p" in low else 0))
        size_ok = 2 if (0.35 <= gb <= 6.5) else (1 if gb <= 14.0 else 0)
        mp4_bonus = 2 if ("mp4" in low or "yify" in low or "yts" in low or "x264" in low or "h264" in low) else (1 if ("x265" in low or "hevc" in low) else 0)
        return (res_score, size_ok, mp4_bonus, entry["seeders"])

    items.sort(key=_rank, reverse=True)
    return items[: max(1, min(12, int(limit or 6)))]


_TORRENT_NOISE_RE = re.compile(
    r"\b(?:netflix|pbs|nova|bbc|horizon|hbo|disney\+?|apple\s*tv\+?|amazon|prime|youtube|documentary|docuseries|movie|film|full|official|trailer|hd|4k|1080p)\b",
    re.IGNORECASE,
)
_TITLE_STOPWORDS = frozenset(
    {
        "the", "and", "for", "with", "from", "that", "this", "our", "how", "why", "who",
        "what", "when", "where", "your", "into", "over", "under", "about", "part", "season",
        "episode", "film", "movie", "documentary", "full", "official", "video",
    }
)


def _significant_ascii_tokens(text: str) -> list[str]:
    cleaned = _TORRENT_NOISE_RE.sub(" ", text or "")
    raw_tokens = re.findall(r"[a-z0-9]+", cleaned.lower())
    out: list[str] = []
    for tok in raw_tokens:
        if len(tok) < 2:
            continue
        if re.fullmatch(r"(?:19|20)\d\d", tok) or re.fullmatch(r"s\d+e\d+", tok):
            continue
        if tok in _TITLE_STOPWORDS:
            continue
        if tok not in out:
            out.append(tok)
    return out


def _torrent_matches_title(filename: str, query: str, title: str = "") -> bool:
    """Reject unrelated tracker spam (e.g. random anime) by verifying core title-token overlap."""
    # Prefer English/ASCII tokens from clean title (pre-colon short title first) or query
    source = title.split(":", 1)[0] if (title and ":" in title) else (title or query)
    tokens = _significant_ascii_tokens(source)
    if not tokens:
        tokens = _significant_ascii_tokens(query)
    if not tokens:
        return True
    fname_tokens = set(re.findall(r"[a-z0-9]+", (filename or "").lower()))
    hits = sum(1 for tok in tokens if tok in fname_tokens)
    needed = 1 if len(tokens) == 1 else max(2, (len(tokens) + 1) // 2)
    return hits >= min(needed, len(tokens))


def _ensure_web_mp4(src_path: Path, stage_dir: Path, *, progress_cb=None) -> tuple[Path, str]:
    """Remux non-MP4 downloads (especially MKV with EAC3/AC3 5.1) into +faststart H.264+AAC MP4
    so FilmCraft Web imports them in <100ms with full browser audio compatibility.
    """
    import subprocess
    import proxies as proxies_mod

    if src_path.suffix.lower() == ".mp4":
        return src_path, src_path.name
    ffmpeg = proxies_mod.find_ffmpeg()
    if not ffmpeg or not src_path.is_file():
        return src_path, src_path.name
    out_name = f"{src_path.stem}.mp4"
    out_mp4 = stage_dir / out_name
    # Preserve any embedded text subtitle track as a sidecar .srt BEFORE remuxing so clip_locator hits Tier 2!
    try:
        sub_srt = stage_dir / f"{src_path.stem}.srt"
        sub_proc = subprocess.run(
            [ffmpeg, "-y", "-v", "error", "-i", str(src_path), "-map", "0:s:0", "-f", "srt", str(sub_srt)],
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=45,
            check=False,
        )
        if sub_proc.returncode != 0 or not sub_srt.is_file() or sub_srt.stat().st_size < 16:
            sub_srt.unlink(missing_ok=True)
    except Exception:
        pass
    if progress_cb:
        progress_cb("正在无损封装为浏览器原生 MP4…")
    # Fast path: copy video stream directly (0 video re-encoding, ~5-12s for 5GB), transcode audio to stereo AAC
    cmd_copy = [
        ffmpeg,
        "-y",
        "-v",
        "error",
        "-i",
        str(src_path),
        "-map",
        "0:v:0",
        "-map",
        "0:a:0?",
        "-c:v",
        "copy",
        "-c:a",
        "aac",
        "-ac",
        "2",
        "-b:a",
        "192k",
        "-movflags",
        "+faststart",
        str(out_mp4),
    ]
    proc = subprocess.run(cmd_copy, capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=300, check=False)
    if proc.returncode == 0 and out_mp4.is_file() and out_mp4.stat().st_size > 1024:
        src_path.unlink(missing_ok=True)
        return out_mp4, out_name
    out_mp4.unlink(missing_ok=True)
    # Fallback: video codec not MP4-muxable (e.g. VP9/MPEG2) -> fast libx264
    cmd_enc = [
        ffmpeg,
        "-y",
        "-v",
        "error",
        "-i",
        str(src_path),
        "-map",
        "0:v:0",
        "-map",
        "0:a:0?",
        "-c:v",
        "libx264",
        "-preset",
        "veryfast",
        "-crf",
        "21",
        "-pix_fmt",
        "yuv420p",
        "-c:a",
        "aac",
        "-ac",
        "2",
        "-b:a",
        "192k",
        "-movflags",
        "+faststart",
        str(out_mp4),
    ]
    proc2 = subprocess.run(cmd_enc, capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=900, check=False)
    if proc2.returncode == 0 and out_mp4.is_file() and out_mp4.stat().st_size > 1024:
        src_path.unlink(missing_ok=True)
        return out_mp4, out_name
    out_mp4.unlink(missing_ok=True)
    return src_path, src_path.name


def _torrent_query_variants(query: str, title: str = "") -> list[str]:
    """Generate progressively cleaner torrent search queries so noisy platform words don't yield 0 hits."""
    variants: list[str] = []

    def _add(raw: str) -> None:
        cleaned = re.sub(r"\s+", " ", (raw or "").strip(" -:|：·《》\"'")).strip()
        if len(cleaned) >= 2 and cleaned.lower() not in {v.lower() for v in variants}:
            variants.append(cleaned)

    q = (query or "").strip()
    t = (title or "").strip()
    _add(q)

    # Strip noisy platform / genre tokens like "Netflix documentary", "PBS NOVA", "BBC Horizon"
    if q:
        stripped = _TORRENT_NOISE_RE.sub(" ", q)
        stripped = re.sub(r"[\u4e00-\u9fff：:（）()《》]+", " ", stripped)
        _add(stripped)

    # Extract clean English / ASCII title part (and pre-colon short title for documentaries like "The Age of AI: And Our Human Future")
    for src in (t, q):
        if not src:
            continue
        ascii_only = re.sub(r"[^\x20-\x7E]+", " ", src)
        ascii_only = _TORRENT_NOISE_RE.sub(" ", ascii_only)
        _add(ascii_only)
        if ":" in ascii_only:
            _add(ascii_only.split(":", 1)[0])
        if "：" in src:
            _add(src.split("：", 1)[1])

    _add(t)
    return variants[:5]


def search_torrents_structured(query: str, limit: int = 6, title: str = "") -> dict[str, Any]:
    q = (query or title or "").strip()
    if not q or len(q) > 240:
        raise gateway.Failure("请输入 1～240 字的磁力搜索片名或关键词。", 400)
    variants = _torrent_query_variants(q, title)
    last_preview = ""
    for variant in variants:
        res = agent_mcp_bridge.call_mcp_tool(
            "torrent-search",
            "search_torrents",
            {"user_intent": "find 1080p movie or documentary video for video editing", "query": variant},
        )
        raw_text = res.get("text") or ""
        last_preview = raw_text[:500]
        items = parse_torrent_search_text(raw_text, limit=max(limit * 2, 10))
        items = [it for it in items if _torrent_matches_title(it.get("filename", ""), variant, title)][: max(1, min(12, int(limit or 6)))]
        if items:
            return {"query": variant, "count": len(items), "results": items, "raw_preview": last_preview}
    return {"query": q, "count": 0, "results": [], "raw_preview": last_preview}


def resolve_magnet_from_torrent_id(torrent_id: str) -> str:
    tid = (torrent_id or "").strip()
    if not tid:
        raise gateway.Failure("缺少 torrent_id。", 400)
    res = agent_mcp_bridge.call_mcp_tool("torrent-search", "get_torrent", {"torrent_id": tid})
    match = MAGNET_RE.search(res.get("text") or "")
    if not match:
        raise gateway.Failure("未从 torrent-search MCP 返回结果中解析到有效的 magnet 磁力链接。", 502)
    return match.group(0)


# ---------------------------------------------------------------------------
# 2. Push Magnet -> OpenList Offline Download (115 / Quark / qBittorrent)
# ---------------------------------------------------------------------------


def push_torrent_to_openlist(
    store: storage_mod.Storage,
    *,
    torrent_id: str = "",
    magnet: str = "",
    target_path: str = "",
    tool: str = "",
) -> dict[str, Any]:
    cfg = _load_raw_config(store)
    link = (magnet or "").strip()
    if not link and torrent_id.strip():
        link = resolve_magnet_from_torrent_id(torrent_id.strip())
    if not link or not link.lower().startswith(("magnet:?", "http://", "https://")):
        raise gateway.Failure("请提供有效的 magnet 磁力链接或 torrent_id。", 400)

    dest = (target_path or cfg["target_path"] or "/").strip()
    if not dest.startswith("/"):
        dest = "/" + dest

    tools_resp = _openlist_json(cfg["url"], "/api/public/offline_download_tools", method="GET", timeout=5.0)
    avail_tools = [str(t) for t in (tools_resp.get("data") or []) if str(t).strip()] if isinstance(tools_resp.get("data"), list) else []
    chosen_tool = _pick_offline_tool(avail_tools, (tool or cfg["tool"]).strip(), dest)

    if link.lower().startswith("magnet:?") and chosen_tool.lower() == "simplehttp":
        raise gateway.Failure(
            "当前 OpenList 仅启用了 SimpleHttp（不支持磁力链接）。请先在 OpenList 后台（http://127.0.0.1:5244/@manage）挂载 115 网盘 / 夸克网盘（或在「设置 → 其他」配置 qBittorrent/Aria2），然后刷新重试。",
            400,
        )

    # Best-effort ensure folder exists (ignore error if already exists or root)
    if dest != "/" and dest.count("/") >= 2:
        try:
            _openlist_authed(store, cfg, "/api/fs/mkdir", method="POST", body={"path": dest}, timeout=6.0)
        except gateway.Failure:
            pass

    resp = _openlist_authed(
        store,
        cfg,
        "/api/fs/add_offline_download",
        method="POST",
        body={
            "path": dest,
            "urls": [link],
            "tool": chosen_tool,
            "delete_policy": "delete_on_upload_succeed",
        },
        timeout=20.0,
    )
    if int(resp.get("code") or 0) != 200:
        msg = str(resp.get("message") or "推送离线下载失败")
        raise gateway.Failure(f"OpenList 离线下载失败（tool={chosen_tool}, path={dest}）：{msg}", 502)

    data = resp.get("data") if isinstance(resp.get("data"), dict) else {}
    return {
        "ok": True,
        "path": dest,
        "tool": chosen_tool,
        "magnet": link[:240],
        "tasks": data.get("tasks") or [],
    }


# ---------------------------------------------------------------------------
# 3. Browse OpenList Folder & Pull Video -> Z:\FilmLibrary\Films or Project Bin
# ---------------------------------------------------------------------------


def list_openlist_files(store: storage_mod.Storage, path: str = "") -> dict[str, Any]:
    cfg = _load_raw_config(store)
    target = (path or cfg["target_path"] or "/").strip()
    if not target.startswith("/"):
        target = "/" + target
    resp = _openlist_authed(
        store,
        cfg,
        "/api/fs/list",
        method="POST",
        body={"path": target, "page": 1, "per_page": 100, "refresh": True},
        timeout=12.0,
    )
    if int(resp.get("code") or 0) != 200:
        msg = str(resp.get("message") or "无法读取 OpenList 目录")
        raise gateway.Failure(f"读取 OpenList 目录失败（{target}）：{msg}", 502)

    content = ((resp.get("data") or {}).get("content")) or []
    entries: list[dict[str, Any]] = []
    for item in content:
        if not isinstance(item, dict):
            continue
        name = str(item.get("name") or "").strip()
        if not name:
            continue
        is_dir = bool(item.get("is_dir"))
        ext = Path(name).suffix.lower()
        if not is_dir and ext not in VIDEO_EXTS:
            continue
        full_path = f"{target.rstrip('/')}/{name}" if target != "/" else f"/{name}"
        size = int(item.get("size") or 0)
        entries.append(
            {
                "name": name,
                "path": full_path,
                "is_dir": is_dir,
                "size": size,
                "size_mb": round(size / (1024 * 1024), 1),
                "modified": str(item.get("modified") or "")[:19],
            }
        )
    entries.sort(key=lambda e: (0 if e["is_dir"] else 1, e["name"].lower()))
    return {"path": target, "count": len(entries), "entries": entries}


def _update_pull_job(job_id: str, **fields: Any) -> None:
    with _PULL_LOCK:
        job = _PULL_JOBS.get(job_id)
        if job:
            job.update(fields)


def _run_openlist_pull_job(store: storage_mod.Storage, job_id: str) -> None:
    with _PULL_LOCK:
        job = _PULL_JOBS.get(job_id)
        if not job:
            return
        ol_path = job["ol_path"]
        destination = job["destination"]
        project_id = job["project_id"]
        card_key = job["card_key"]

    cfg = _load_raw_config(store)
    stage_dir = Path(tempfile.mkdtemp(prefix=f"majitv-ol-{job_id}-"))
    try:
        _update_pull_job(job_id, status="downloading", stage_label="正在向 OpenList 获取直链…", percent=3.0)
        meta = _openlist_authed(store, cfg, "/api/fs/get", method="POST", body={"path": ol_path}, timeout=15.0)
        if int(meta.get("code") or 0) != 200 or not isinstance(meta.get("data"), dict):
            raise RuntimeError(str(meta.get("message") or "OpenList 未返回文件详情"))
        info = meta["data"]
        name = str(info.get("name") or Path(ol_path).name or "video.mp4").strip()
        raw_url = str(info.get("raw_url") or "").strip()
        sign = str(info.get("sign") or "").strip()
        if not raw_url:
            raw_url = f"{cfg['url']}/d{quote(ol_path, safe='/')}"
            if sign:
                raw_url += f"?sign={quote(sign, safe='')}"

        safe_name = re.sub(r'[<>:"/\\|?*]+', "_", name).strip() or "openlist_video.mp4"
        tmp_file = stage_dir / safe_name
        hdrs = _download_headers_from_meta(info)
        req = Request(raw_url, headers=hdrs)
        opener = _local_opener()

        with opener.open(req, timeout=60) as resp:
            total = int(resp.headers.get("Content-Length") or info.get("size") or 0)
            if total > MAX_PULL_BYTES:
                raise RuntimeError("视频体积超出 25 GB 安全上限。")
            downloaded = 0
            last_tick = 0.0
            with open(tmp_file, "wb") as handle:
                while True:
                    chunk = resp.read(512 * 1024)
                    if not chunk:
                        break
                    handle.write(chunk)
                    downloaded += len(chunk)
                    if downloaded > MAX_PULL_BYTES:
                        raise RuntimeError("视频体积超出 25 GB 安全上限。")
                    now = time.monotonic()
                    if now - last_tick >= 0.4:
                        last_tick = now
                        pct = min(85.0, (downloaded / total) * 85.0) if total > 0 else 40.0
                        mb = downloaded / (1024 * 1024)
                        tot_mb = total / (1024 * 1024) if total > 0 else 0.0
                        lbl = f"拉取中 {mb:.1f} / {tot_mb:.0f} MB…" if tot_mb > 0 else f"拉取中 {mb:.1f} MB…"
                        _update_pull_job(job_id, status="downloading", stage_label=lbl, percent=round(pct, 1))

        if destination == "library":
            _update_pull_job(job_id, status="moving", stage_label="正在写入 Z:\\FilmLibrary\\Films…", percent=92.0)
            target_dir = media_downloader.films_dir()
            target_dir.mkdir(parents=True, exist_ok=True)
            final_path = target_dir / safe_name
            if final_path.exists():
                final_path = target_dir / f"{final_path.stem}_{job_id[:6]}{final_path.suffix}"
            shutil.move(str(tmp_file), str(final_path))
            _update_pull_job(
                job_id,
                status="done",
                stage_label=f"已拉进镜头库：{final_path.name}",
                percent=100.0,
                saved_path=str(final_path),
            )
        else:
            tmp_file, safe_name = _ensure_web_mp4(
                tmp_file,
                stage_dir,
                progress_cb=lambda lbl: _update_pull_job(job_id, status="ingesting", stage_label=lbl, percent=86.0),
            )
            _update_pull_job(job_id, status="ingesting", stage_label="正在导入工程并生成 720p 代理…", percent=88.0)
            record = store.ingest_local_file(tmp_file, safe_name, move=True)
            file_id = record["id"]
            proxy = record.get("proxy") or {}
            deadline = time.monotonic() + 180.0
            while str(proxy.get("status") or "") in {"queued", "running"} and time.monotonic() < deadline:
                time.sleep(0.45)
                proxy = store.get_proxy_status(file_id)
            p_ready = str(proxy.get("status") or "") == "ready"
            _update_pull_job(
                job_id,
                status="done",
                stage_label="已导入当前工程素材箱",
                percent=100.0,
                file_id=file_id,
                name=record["name"],
                virtual_path=record["path"],
                file_url=record["url"],
                bytes=record["bytes"],
                proxy_path=str(proxy.get("path") or "") if p_ready else "",
                proxy_url=str(proxy.get("url") or "") if p_ready else "",
                proxy_bytes=int(proxy.get("bytes") or 0) if p_ready else 0,
            )
            if project_id and card_key:
                project_media_ingest._persist_card_import_state(
                    store,
                    project_id,
                    card_key,
                    {
                        "imported_file_id": file_id,
                        "imported_name": record["name"],
                        "imported_virtual_path": record["path"],
                        "imported_file_url": record["url"],
                        "imported_bytes": record["bytes"],
                    },
                )
    except Exception as exc:
        _update_pull_job(job_id, status="failed", stage_label="拉取失败", error=str(exc)[:260])
    finally:
        shutil.rmtree(stage_dir, ignore_errors=True)


def enqueue_openlist_pull(
    store: storage_mod.Storage,
    *,
    ol_path: str,
    destination: str = "library",
    project_id: str = "",
    card_key: str = "",
) -> dict[str, Any]:
    clean_path = (ol_path or "").strip()
    if not clean_path or not clean_path.startswith("/"):
        raise gateway.Failure("请指定以 / 开头的 OpenList 文件路径。", 400)
    dest = "project" if (destination or "").strip().lower() == "project" else "library"
    job_id = uuid.uuid4().hex[:10]
    job: dict[str, Any] = {
        "job_id": job_id,
        "ol_path": clean_path,
        "name": Path(clean_path).name,
        "destination": dest,
        "project_id": (project_id or "").strip(),
        "card_key": (card_key or "").strip(),
        "status": "queued",
        "stage_label": "排队从 OpenList 拉取…",
        "percent": 0.0,
        "saved_path": "",
        "file_id": "",
        "virtual_path": "",
        "file_url": "",
        "bytes": 0,
        "proxy_path": "",
        "proxy_url": "",
        "proxy_bytes": 0,
        "error": "",
        "created_at": datetime.now(timezone.utc).isoformat(),
    }
    with _PULL_LOCK:
        _PULL_JOBS[job_id] = job
        _PULL_ORDER.append(job_id)
        while len(_PULL_ORDER) > 32:
            old = _PULL_ORDER.pop(0)
            _PULL_JOBS.pop(old, None)
    _PULL_POOL.submit(_run_openlist_pull_job, store, job_id)
    return {"job": dict(job)}


def list_openlist_pull_jobs() -> dict[str, Any]:
    with _PULL_LOCK:
        jobs = [dict(_PULL_JOBS[jid]) for jid in reversed(_PULL_ORDER) if jid in _PULL_JOBS]
    return {"jobs": jobs, "has_active": any(j["status"] in {"queued", "downloading", "moving", "ingesting"} for j in jobs)}


# ---------------------------------------------------------------------------
# 4. 1-Click Auto-Ingest: Magnet Search -> OpenList 115 Offline -> Project Bin
# ---------------------------------------------------------------------------

BTIH_RE = re.compile(r"btih:([0-9a-fA-F]{32,40}|[A-Z2-7]{32})", re.IGNORECASE)


def _download_headers_from_meta(info: dict[str, Any]) -> dict[str, str]:
    headers: dict[str, str] = {"User-Agent": OPENLIST_UA}
    raw_hdr = info.get("header")
    parsed_hdr: Any = None
    if isinstance(raw_hdr, dict):
        parsed_hdr = raw_hdr
    elif isinstance(raw_hdr, str) and raw_hdr.strip().startswith("{"):
        try:
            parsed_hdr = json.loads(raw_hdr)
        except json.JSONDecodeError:
            parsed_hdr = None
    if isinstance(parsed_hdr, dict):
        for k, v in parsed_hdr.items():
            val = v[0] if isinstance(v, list) and v else str(v or "")
            if k and val:
                headers[str(k)] = str(val)
    return headers


def _extract_magnet_key(magnet: str) -> str:
    m = BTIH_RE.search(magnet or "")
    if m:
        return f"ol:{m.group(1).lower()}"
    return project_media_ingest.extract_video_id(magnet or "")


def _find_main_video_in_openlist_dir(store: storage_mod.Storage, cfg: dict[str, Any], cloud_dir: str) -> dict[str, Any] | None:
    """Scan `cloud_dir` (and 1 level of subfolders) for the main video file, skipping tiny sample clips."""
    candidates: list[dict[str, Any]] = []

    def _scan(path: str, depth: int) -> None:
        resp = _openlist_authed(store, cfg, "/api/fs/list", method="POST", body={"path": path, "page": 1, "per_page": 100, "refresh": True}, timeout=12.0)
        if int(resp.get("code") or 0) != 200:
            return
        content = ((resp.get("data") or {}).get("content")) or []
        for entry in content:
            if not isinstance(entry, dict):
                continue
            name = str(entry.get("name") or "").strip()
            if not name:
                continue
            full = f"{path.rstrip('/')}/{name}" if path != "/" else f"/{name}"
            if entry.get("is_dir"):
                if depth < 2:
                    _scan(full, depth + 1)
            else:
                ext = Path(name).suffix.lower()
                if ext in VIDEO_EXTS:
                    size = int(entry.get("size") or 0)
                    candidates.append({"name": name, "path": full, "size": size})

    _scan(cloud_dir, 0)
    if not candidates:
        return None
    non_sample = [c for c in candidates if "sample" not in c["name"].lower() and c["size"] >= 15 * 1024 * 1024]
    pool = non_sample or candidates
    pool.sort(key=lambda c: c["size"], reverse=True)
    return pool[0]


def _parse_openlist_error(raw: str) -> tuple[int, str]:
    """Extract `(errcode, clean_message)` from OpenList / 115 error strings without leaking base64 `data` blobs."""
    text = (raw or "").strip()
    if not text:
        return 0, ""
    errcode = 0
    msg = ""
    # Locate embedded JSON object (e.g. `failed to add offline download task: {"data":"...","errcode":10008,"error_msg":"..."}`)
    start = text.find("{")
    end = text.rfind("}")
    if start != -1 and end > start:
        try:
            obj = json.loads(text[start : end + 1])
            if isinstance(obj, dict):
                errcode = int(obj.get("errcode") or obj.get("errno") or 0)
                msg = str(obj.get("error_msg") or obj.get("error") or obj.get("message") or "").strip()
        except Exception:
            pass
    if not errcode:
        m_code = re.search(r'"(?:errcode|errno)"\s*:\s*(\d+)', text)
        if m_code:
            errcode = int(m_code.group(1))
    if not msg:
        m_msg = re.search(r'"error_msg"\s*:\s*"([^"]+)"', text)
        if m_msg:
            msg = m_msg.group(1).strip()

    if errcode == 99 or "请重新登录" in msg or "user not login" in text.lower():
        return 99, "115 网盘登录状态已失效（errno 99），请在 OpenList 后台重新扫码登录 /115 后重试。"
    if errcode == 10008 or "任务已存在" in msg:
        return 10008, "该磁力已在 115 离线队列中（任务已存在，可能为冷门无源种子）。"
    if msg:
        return errcode, f"{msg} (errcode {errcode})" if errcode else msg
    # Strip huge `"data":"..."` blobs if JSON parsing failed
    scrubbed = re.sub(r'"data"\s*:\s*"[^"]{40,}"', '"data":"<omitted>"', text)
    return errcode, scrubbed[:180]


def _active_openlist_offline_hashes(store: storage_mod.Storage, cfg: dict[str, Any]) -> set[str]:
    """Return lowercase BTIH hashes currently sitting in OpenList's `undone` offline queue."""
    hashes: set[str] = set()
    try:
        tr = _openlist_authed(store, cfg, "/api/admin/task/offline_download/undone", method="GET", timeout=6.0)
        if int(tr.get("code") or 0) == 200 and isinstance(tr.get("data"), list):
            for tk in tr["data"]:
                if not isinstance(tk, dict):
                    continue
                m = BTIH_RE.search(str(tk.get("name") or ""))
                if m:
                    hashes.add(m.group(1).lower())
    except gateway.Failure:
        pass
    return hashes


def _check_openlist_task_status(store: storage_mod.Storage, cfg: dict[str, Any], task_id: str) -> tuple[bool, int, str, float]:
    """Return `(is_done, errcode, clean_error, progress)` for a submitted OpenList offline task."""
    if not task_id:
        return False, 0, "", 0.0
    for sub in ("done", "undone"):
        try:
            tr = _openlist_authed(store, cfg, f"/api/admin/task/offline_download/{sub}", method="GET", timeout=6.0)
            if int(tr.get("code") or 0) != 200 or not isinstance(tr.get("data"), list):
                continue
            for tk in tr["data"]:
                if isinstance(tk, dict) and str(tk.get("id") or "") == task_id:
                    raw_err = str(tk.get("error") or "").strip()
                    prog = float(tk.get("progress") or 0.0)
                    if raw_err:
                        code, clean = _parse_openlist_error(raw_err)
                        return True, code, clean, prog
                    if sub == "done":
                        return True, 0, "", 100.0
                    return False, 0, "", prog
        except gateway.Failure:
            pass
    return False, 0, "", 0.0


def _try_fallback_yt_or_ia(
    store: storage_mod.Storage,
    job_id: str,
    stage_dir: Path,
    *,
    query: str,
    title: str,
    category: str,
    reason_prefix: str = "未命中磁力",
) -> bool:
    """Cascade to Tier 2 (YouTube 1080p) and Tier 3 (Internet Archive). Returns True if handed off."""
    yt_query = f"{query or title} full documentary" if category == "documentaries" and "documentary" not in (query or title).lower() else (query or title)
    project_media_ingest._update_job(job_id, status="downloading", stage_label=f"{reason_prefix}，自动检索 YouTube 1080p 片源…", percent=12.0)
    yt_cands: list[dict[str, Any]] = []
    try:
        yt_res = project_media_ingest.search_candidates(store, yt_query, limit=3)
        yt_cands = yt_res.get("results") or []
    except Exception:
        yt_cands = []
    if yt_cands:
        yt_cands.sort(key=lambda c: int(c.get("duration_sec") or 0), reverse=True)
        best_yt = yt_cands[0]
        with project_media_ingest._JOBS_LOCK:
            if job_id in project_media_ingest._JOBS:
                project_media_ingest._JOBS[job_id]["url"] = best_yt["url"]
                project_media_ingest._JOBS[job_id]["video_key"] = best_yt["id"]
                project_media_ingest._JOBS[job_id]["title"] = best_yt.get("title") or title
        shutil.rmtree(stage_dir, ignore_errors=True)
        project_media_ingest._run_project_ingest_job(store, job_id)
        return True

    ia_q = _torrent_query_variants(query or title, title)[-1] if (query or title) else title
    project_media_ingest._update_job(job_id, status="downloading", stage_label="自动检索 Internet Archive 公开档案…", percent=14.0)
    ia_cands: list[dict[str, Any]] = []
    try:
        ia_res = media_integrations.search_ia_videos(store, ia_q, limit=2)
        ia_cands = ia_res.get("results") or []
    except Exception:
        ia_cands = []
    if ia_cands:
        best_ia = ia_cands[0]
        with project_media_ingest._JOBS_LOCK:
            if job_id in project_media_ingest._JOBS:
                project_media_ingest._JOBS[job_id]["url"] = best_ia["url"]
                project_media_ingest._JOBS[job_id]["video_key"] = f"ia:{best_ia['id']}"
                project_media_ingest._JOBS[job_id]["title"] = best_ia.get("title") or title
        shutil.rmtree(stage_dir, ignore_errors=True)
        media_integrations._run_ia_ingest_job(store, job_id)
        return True
    return False


def _run_openlist_auto_ingest_job(store: storage_mod.Storage, job_id: str) -> None:
    with project_media_ingest._JOBS_LOCK:
        job = project_media_ingest._JOBS.get(job_id)
        if not job:
            return
        project_id = job["project_id"]
        card_key = job["card_key"]
        query = job["query"]
        title = job["title"]
        category = job.get("category") or "movies"
        raw_magnet = job["url"]
        torrent_id = job.get("torrent_id") or ""

    stage_dir = Path(tempfile.mkdtemp(prefix=f"majitv-olauto-{job_id}-"))
    try:
        cfg = _load_raw_config(store)
        explicit_source = bool(raw_magnet.strip() or torrent_id.strip())
        candidate_magnets: list[tuple[str, str]] = []
        if raw_magnet.strip():
            candidate_magnets.append((raw_magnet.strip(), title))
        elif torrent_id.strip():
            project_media_ingest._update_job(job_id, status="downloading", stage_label="正在提取磁力链接…", percent=8.0)
            candidate_magnets.append((resolve_magnet_from_torrent_id(torrent_id.strip()), title))
        else:
            project_media_ingest._update_job(job_id, status="downloading", stage_label="正在搜索最佳 1080p 片源…", percent=6.0)
            results: list[dict[str, Any]] = []
            try:
                sr = search_torrents_structured(query or title, limit=6, title=title)
                results = sr.get("results") or []
            except Exception:
                results = []
            if results:
                project_media_ingest._update_job(job_id, status="downloading", stage_label="已找到候选磁力，正在提取链接…", percent=12.0)
                seen_keys: set[str] = set()
                for cand in results[:4]:
                    try:
                        mag = resolve_magnet_from_torrent_id(cand["id"])
                    except Exception:
                        continue
                    key = _extract_magnet_key(mag)
                    if key in seen_keys:
                        continue
                    seen_keys.add(key)
                    candidate_magnets.append((mag, cand.get("filename") or title))
                    if len(candidate_magnets) >= 3:
                        break
            if not candidate_magnets:
                if _try_fallback_yt_or_ia(store, job_id, stage_dir, query=query, title=title, category=category):
                    return
                raise RuntimeError("磁力 / YouTube / 档案馆均未搜到该片源，可点「选片源」手动粘贴磁力或链接。")

        _ensure_token(store, cfg, force_refresh=False)
        active_hashes = _active_openlist_offline_hashes(store, cfg) if not explicit_source else set()

        # Prefer candidates not already stuck in OpenList undone queue, and check local cache first
        magnet = ""
        picked_name = title
        cached = None
        for cand_mag, cand_name in candidate_magnets:
            ck = _extract_magnet_key(cand_mag)
            hit = project_media_ingest.lookup_cached_video(store, ck)
            if hit:
                magnet, picked_name, cached = cand_mag, cand_name, hit
                break

        reused = False
        if cached:
            reused = True
            video_key = _extract_magnet_key(magnet)
            project_media_ingest._update_job(job_id, status="proxying", stage_label="命中本地缓存，直接导入工程…", percent=82.0, reused_cache=True)
            file_id = cached["file_id"]
            clean_name = cached["name"]
            virtual_path = cached["path"]
            file_url = cached["url"]
            file_bytes = cached["bytes"]
            proxy_status = store.ensure_proxy(file_id)
        else:
            base_target = (cfg["target_path"] or "/").strip().rstrip("/")
            if not base_target or base_target == "/":
                status_snap = get_openlist_status(store)
                mounts = status_snap.get("mounts") or []
                base_target = mounts[0].rstrip("/") if mounts else "/115"

            # Filter out hashes already stuck at 0% in 115 undone queue (avoid 10008 duplicate error)
            fresh_cands = []
            for cand_mag, cand_name in candidate_magnets:
                m_hash = BTIH_RE.search(cand_mag)
                if m_hash and m_hash.group(1).lower() in active_hashes:
                    continue
                fresh_cands.append((cand_mag, cand_name))

            video_entry: dict[str, Any] | None = None
            last_err = "115 云端离线未命中秒存（种子可能已冷门断种）。"
            for idx, (cand_mag, cand_name) in enumerate(fresh_cands):
                suffix = job_id if idx == 0 else f"{job_id}_{idx}"
                cloud_dir = f"{base_target}/FilmCraft/{suffix}" if "/FilmCraft" not in base_target else f"{base_target}/{suffix}"
                lbl_prefix = f"候选 {idx + 1}/{len(fresh_cands)}：" if len(fresh_cands) > 1 else ""
                project_media_ingest._update_job(job_id, status="downloading", stage_label=f"{lbl_prefix}已推 115 云端离线，等待秒存…", percent=18.0)
                try:
                    push_res = push_torrent_to_openlist(store, magnet=cand_mag, target_path=cloud_dir)
                except gateway.Failure as ferr:
                    code, clean = _parse_openlist_error(str(ferr))
                    if code == 99:
                        raise RuntimeError(clean) from None
                    last_err = clean or str(ferr)
                    continue
                tasks = push_res.get("tasks") or []
                ol_task_id = str(tasks[0].get("id") or "") if tasks and isinstance(tasks[0], dict) else ""

                # Poll for 115 instant-save (2–6s) or active progress; bail out after 26s if stuck at 0% (cold torrent)
                cold_deadline = time.monotonic() + (26.0 if not explicit_source else 90.0)
                offline_deadline = time.monotonic() + 480.0
                poll_idx = 0
                cand_err = ""
                while time.monotonic() < offline_deadline:
                    time.sleep(2.0 if poll_idx < 10 else 4.0)
                    poll_idx += 1
                    video_entry = _find_main_video_in_openlist_dir(store, cfg, cloud_dir)
                    if video_entry is not None:
                        magnet, picked_name = cand_mag, cand_name
                        break
                    done, errcode, clean_err, prog = _check_openlist_task_status(store, cfg, ol_task_id)
                    if clean_err:
                        if errcode == 99:
                            raise RuntimeError(clean_err)
                        cand_err = clean_err
                        break
                    if done:
                        video_entry = _find_main_video_in_openlist_dir(store, cfg, cloud_dir)
                        if video_entry is not None:
                            magnet, picked_name = cand_mag, cand_name
                        break
                    if prog <= 0.0 and time.monotonic() >= cold_deadline:
                        cand_err = "115 云端 0% 进度（该磁力无秒存缓存，自动切换下一备选源）"
                        break
                    pct = min(28.0, 18.0 + poll_idx * 0.5)
                    project_media_ingest._update_job(job_id, status="downloading", stage_label=f"{lbl_prefix}115 云端离线下载中…", percent=round(pct, 1))

                if video_entry is not None:
                    break
                if cand_err:
                    last_err = cand_err

            if video_entry is None:
                # Automatic Tier 2 (YouTube 1080p) -> Tier 3 (Internet Archive) fallback when 115 magnets fail or stall!
                if not explicit_source and _try_fallback_yt_or_ia(
                    store,
                    job_id,
                    stage_dir,
                    query=query,
                    title=title,
                    category=category,
                    reason_prefix="115 磁力冷门/重复，改试备选源",
                ):
                    return
                raise RuntimeError(f"115 云端离线失败：{last_err}")

            video_key = _extract_magnet_key(magnet)

            project_media_ingest._update_job(job_id, status="downloading", stage_label="115 秒存完成，正在高速拉回工程…", percent=30.0)
            meta = _openlist_authed(store, cfg, "/api/fs/get", method="POST", body={"path": video_entry["path"]}, timeout=15.0)
            if int(meta.get("code") or 0) != 200 or not isinstance(meta.get("data"), dict):
                raise RuntimeError(str(meta.get("message") or "无法从 OpenList 获取文件直链"))
            info = meta["data"]
            raw_name = str(info.get("name") or video_entry["name"] or "movie.mp4").strip()
            raw_url = str(info.get("raw_url") or "").strip()
            sign = str(info.get("sign") or "").strip()
            if not raw_url:
                raw_url = f"{cfg['url']}/d{quote(video_entry['path'], safe='/')}"
                if sign:
                    raw_url += f"?sign={quote(sign, safe='')}"

            safe_name = re.sub(r'[<>:"/\\|?*]+', "_", raw_name).strip() or "movie.mp4"
            tmp_file = stage_dir / safe_name
            req = Request(raw_url, headers=_download_headers_from_meta(info))
            opener = _local_opener()
            started = time.monotonic()
            with opener.open(req, timeout=60) as resp:
                total = int(resp.headers.get("Content-Length") or info.get("size") or video_entry.get("size") or 0)
                if total > MAX_PULL_BYTES:
                    raise RuntimeError("视频体积超出 25 GB 安全上限。")
                downloaded = 0
                last_tick = 0.0
                with open(tmp_file, "wb") as handle:
                    while True:
                        chunk = resp.read(512 * 1024)
                        if not chunk:
                            break
                        handle.write(chunk)
                        downloaded += len(chunk)
                        if downloaded > MAX_PULL_BYTES:
                            raise RuntimeError("视频体积超出 25 GB 安全上限。")
                        now = time.monotonic()
                        if now - last_tick >= 0.4:
                            last_tick = now
                            pct = 30.0 + min(48.0, (downloaded / total) * 48.0) if total > 0 else 55.0
                            mb = downloaded / (1024 * 1024)
                            tot_mb = total / (1024 * 1024) if total > 0 else 0.0
                            spd = mb / max(0.2, now - started)
                            lbl = f"正在从 115 拉回 {mb:.0f} / {tot_mb:.0f} MB…" if tot_mb > 0 else f"正在从 115 拉回 {mb:.0f} MB…"
                            project_media_ingest._update_job(
                                job_id,
                                status="downloading",
                                stage_label=lbl,
                                percent=round(pct, 1),
                                speed=f"{spd:.1f} MB/s",
                            )

            tmp_file, safe_name = _ensure_web_mp4(
                tmp_file,
                stage_dir,
                progress_cb=lambda lbl: project_media_ingest._update_job(job_id, status="ingesting", stage_label=lbl, percent=79.0, speed=""),
            )
            project_media_ingest._update_job(job_id, status="ingesting", stage_label="正在写入工程素材库…", percent=80.0, speed="")
            record = store.ingest_local_file(tmp_file, safe_name, move=True)
            file_id = record["id"]
            clean_name = record["name"]
            virtual_path = record["path"]
            file_url = record["url"]
            file_bytes = record["bytes"]
            proxy_status = record.get("proxy") or {}
            project_media_ingest.record_cached_video(store, video_key, record, source_url=magnet[:240], title=picked_name or clean_name)

        deadline = time.monotonic() + 300.0
        while str(proxy_status.get("status") or "") in {"queued", "running"} and time.monotonic() < deadline:
            p_frac = float(proxy_status.get("progress") or 0.0)
            project_media_ingest._update_job(
                job_id,
                status="proxying",
                stage_label=f"正在生成 720p 流畅代理 {int(round(p_frac * 100))}%…",
                percent=round(82.0 + min(1.0, max(0.0, p_frac)) * 16.0, 1),
            )
            time.sleep(0.5)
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
                "imported_source_url": magnet[:240],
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
        project_media_ingest._update_job(job_id, status="failed", stage_label="一键导入失败", error=str(exc)[:260])
    finally:
        shutil.rmtree(stage_dir, ignore_errors=True)


def enqueue_openlist_auto_ingest(
    store: storage_mod.Storage,
    *,
    project_id: str,
    card_key: str,
    category: str = "movies",
    query: str = "",
    title: str = "",
    torrent_id: str = "",
    magnet: str = "",
) -> dict[str, Any]:
    clean_q = (query or "").strip()
    clean_title = (title or "").strip()
    clean_tid = (torrent_id or "").strip()
    clean_mag = (magnet or "").strip()
    if not (clean_q or clean_title or clean_tid or clean_mag):
        raise gateway.Failure("缺少片名、torrent_id 或磁力链接。", 400)

    job_id = uuid.uuid4().hex[:10]
    job: dict[str, Any] = {
        "job_id": job_id,
        "project_id": (project_id or "").strip(),
        "card_key": (card_key or "").strip(),
        "category": (category or "movies").strip(),
        "url": clean_mag,
        "query": clean_q or clean_title,
        "torrent_id": clean_tid,
        "video_key": _extract_magnet_key(clean_mag) if clean_mag else "",
        "title": (clean_title or clean_q or "电影素材")[:160],
        "scenes_to_clip": "",
        "status": "queued",
        "stage_label": "排队一键导入…",
        "percent": 2.0,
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
    project_media_ingest._EXECUTOR.submit(_run_openlist_auto_ingest_job, store, job_id)
    return {"job": project_media_ingest._snapshot_job(job)}


def enqueue_openlist_auto_ingest_batch(
    store: storage_mod.Storage,
    *,
    project_id: str,
    items: list[dict[str, Any]],
) -> dict[str, Any]:
    if not isinstance(items, list) or not items:
        raise gateway.Failure("没有可一键导入的影视推荐项。", 400)
    jobs: list[dict[str, Any]] = []
    for entry in items[:10]:
        if not isinstance(entry, dict):
            continue
        q = str(entry.get("query") or "").strip()
        t = str(entry.get("title") or "").strip()
        if not (q or t):
            continue
        res = enqueue_openlist_auto_ingest(
            store,
            project_id=project_id,
            card_key=str(entry.get("card_key") or "").strip(),
            category=str(entry.get("category") or "movies").strip(),
            query=q,
            title=t,
        )
        jobs.append(res["job"])
    return {"count": len(jobs), "jobs": jobs}
