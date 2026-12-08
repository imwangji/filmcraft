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
import project_media_ingest
import storage as storage_mod

DEFAULT_OPENLIST_URL = "http://127.0.0.1:5244"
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
    headers = {"Accept": "application/json"}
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
                                    "error": str(tk.get("error") or "")[:200],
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

    def _rank(entry: dict[str, Any]) -> tuple[int, int, int]:
        low = entry["filename"].lower()
        res_score = 3 if ("1080p" in low or "2160p" in low or "4k" in low) else (1 if "720p" in low else 0)
        codec_score = 1 if ("x264" in low or "h264" in low or "x265" in low or "hevc" in low or "mp4" in low) else 0
        return (res_score, codec_score, entry["seeders"])

    items.sort(key=_rank, reverse=True)
    return items[: max(1, min(12, int(limit or 6)))]


def search_torrents_structured(query: str, limit: int = 6) -> dict[str, Any]:
    q = (query or "").strip()
    if not q or len(q) > 240:
        raise gateway.Failure("请输入 1～240 字的磁力搜索片名或关键词。", 400)
    res = agent_mcp_bridge.call_mcp_tool(
        "torrent-search",
        "search_torrents",
        {"user_intent": "find 1080p movie or documentary video for video editing", "query": q},
    )
    items = parse_torrent_search_text(res.get("text") or "", limit=limit)
    return {"query": q, "count": len(items), "results": items, "raw_preview": (res.get("text") or "")[:500]}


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
        req = Request(raw_url, headers={"User-Agent": "FilmCraft-MAJITV/1.0"})
        opener = _local_opener() if raw_url.startswith(("http://127.0.0.1", "http://localhost")) else None
        open_fn = opener.open if opener is not None else urlopen

        with open_fn(req, timeout=60) as resp:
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
