"""Serve a FilmCraft MAJI TV release, same-origin AI endpoints, and separated project/file storage."""

import argparse
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import subprocess
import threading
import time
from urllib.error import HTTPError, URLError
from urllib.parse import parse_qs, quote, unquote, urlsplit
from urllib.request import ProxyHandler, Request, build_opener

import agent_mcp_bridge
import clip_asset_search
import gateway
import media_downloader
import media_integrations
import auto_broll
import clip_locator
import openlist_bridge
import packaging_renderer
import rough_cut
import project_media_ingest
import range_transcribe
import source_planner
import storage

API = "/api/v1/range-ai"
STORAGE_API = "/api/v1/storage"
ANALYZER_API = "/api/v1/packaging-analyzer"
DEFAULT_ANALYZER_URL = "http://127.0.0.1:8770"
DEFAULT_ANALYZER_START_SCRIPT = r"Z:\2号AI包装系统\start.ps1"
ANALYZER_TIMEOUT_SEC = 240
ANALYZER_BODY_LIMIT = 2 * 1024 * 1024
ANALYZER_ID = re.compile(r"[A-Za-z0-9_-]{1,128}")
REFERENCE = re.compile(r"/v1/shots/[A-Za-z0-9_-]{1,128}/reference\.mp4")
RANGE = re.compile(r"bytes=(?:\d{1,16}-\d{0,16}|-\d{1,16})")
LIMIT = 250 * 1024 * 1024
_ANALYZER_START_LOCK = threading.Lock()


def _direct_opener():
    """HTTP opener that bypasses any system proxy (required for localhost 127.0.0.1 services)."""
    return build_opener(ProxyHandler({}), gateway.NoRedirect())


def _analyzer_base_url() -> str:
    base = os.environ.get("FILMCRAFT_PACKAGING_ANALYZER_URL", DEFAULT_ANALYZER_URL).rstrip("/")
    if not gateway.web_url(base, local=True):
        raise gateway.Failure("请配置有效的 AI 剪辑分析服务地址。", 503)
    return base


def _probe_analyzer_health(base: str, timeout: float = 5.0) -> dict | None:
    req = Request(f"{base}/health", method="GET")
    try:
        with _direct_opener().open(req, timeout=timeout) as resp:
            if resp.status != 200:
                return None
            data = json.loads(resp.read().decode("utf-8"))
            if isinstance(data, dict) and data.get("status") == "ok":
                return data
    except (HTTPError, URLError, OSError, UnicodeDecodeError, json.JSONDecodeError):
        return None
    return None


def _ensure_analyzer_online(base: str) -> dict:
    health = _probe_analyzer_health(base)
    if health is not None:
        return health
    script_raw = os.environ.get("FILMCRAFT_PACKAGING_ANALYZER_START_SCRIPT", DEFAULT_ANALYZER_START_SCRIPT)
    script = Path(script_raw) if script_raw else None
    if os.name == "nt" and script is not None and script.is_file():
        with _ANALYZER_START_LOCK:
            health = _probe_analyzer_health(base)
            if health is not None:
                return health
            try:
                creationflags = getattr(subprocess, "CREATE_NO_WINDOW", 0) | getattr(subprocess, "DETACHED_PROCESS", 0)
                subprocess.Popen(
                    ["powershell", "-NoProfile", "-ExecutionPolicy", "Bypass", "-File", str(script)],
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    creationflags=creationflags,
                )
            except OSError:
                pass
            deadline = time.monotonic() + 10.0
            while time.monotonic() < deadline:
                time.sleep(0.5)
                health = _probe_analyzer_health(base)
                if health is not None:
                    return health
    raise gateway.Failure(
        f"无法连接 AI 剪辑与包装分析服务（{base}），请先启动包装分析服务后重试。",
        503,
    )


def parse_byte_range(header: str, total: int) -> tuple[int, int]:
    """Parse a single RFC 9110 `bytes=...` range against `total` bytes."""
    if total <= 0 or not RANGE.fullmatch(header):
        raise ValueError("invalid range")
    spec = header.removeprefix("bytes=")
    start_s, end_s = spec.split("-", 1)
    if not start_s:
        suffix = int(end_s)
        if suffix <= 0:
            raise ValueError("empty suffix")
        start = max(0, total - suffix)
        end = total - 1
    else:
        start = int(start_s)
        if start >= total:
            raise ValueError("range start past EOF")
        end = int(end_s) if end_s else total - 1
        if end < start:
            raise ValueError("range end before start")
        end = min(end, total - 1)
    return start, end


class Handler(SimpleHTTPRequestHandler):
    def log_message(self, format, *args):
        pass

    def setup(self):
        self.request.settimeout(60)
        super().setup()

    def list_directory(self, path):
        self.send_error(404)
        return None

    def end_headers(self):
        self.send_header("X-Content-Type-Options", "nosniff")
        self.send_header("Cross-Origin-Opener-Policy", "same-origin")
        self.send_header("Cross-Origin-Embedder-Policy", "require-corp")
        super().end_headers()

    def json(self, payload, status=200):
        data = json.dumps(payload, ensure_ascii=False).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(data)

    def read_content_length(self, limit: int) -> int:
        try:
            length = int(self.headers.get("Content-Length", "0"))
        except ValueError:
            raise gateway.Failure("请求缺少有效的 Content-Length。", 400) from None
        if length <= 0:
            raise gateway.Failure("请求体不能为空。", 400)
        if length > limit:
            raise gateway.Failure("请求内容超出了大小限制。", 413)
        return length

    def read_exact(self, length: int) -> bytes:
        chunks: list[bytes] = []
        remaining = length
        while remaining > 0:
            chunk = self.rfile.read(min(remaining, storage.CHUNK_BYTES))
            if not chunk:
                raise gateway.Failure("请求体不完整。", 400)
            chunks.append(chunk)
            remaining -= len(chunk)
        return b"".join(chunks)

    def upload_limit(self, limit: int):
        self.send_response(200)
        self.send_header("X-FilmCraft-Max-Upload-Bytes", str(limit))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()

    def guard(self):
        if self.headers.get("Host", "").lower() not in self.server.allowed_hosts:
            raise gateway.Failure("请求的主机地址与部署配置不符。", 421)
        if self.path.startswith("/api/"):
            origin = self.headers.get("Origin")
            if (origin and origin not in self.server.allowed_origins) or self.headers.get("Sec-Fetch-Site") == "cross-site":
                raise gateway.Failure("请在 FilmCraft 网页内访问该接口。", 403)

    def probe_stack_health(self) -> dict:
        """Probe all 4 local MAJI TV stack services concurrently (bypassing any HTTP proxy)."""
        from concurrent.futures import ThreadPoolExecutor
        import urllib.request

        openlist_cfg = openlist_bridge._load_raw_config(self.server.storage)
        openlist_base = (openlist_cfg.get("url") or "http://127.0.0.1:5244").rstrip("/")
        analyzer_base = (getattr(self.server, "analyzer_url", "") or os.environ.get("FILMCRAFT_PACKAGING_ANALYZER_URL") or DEFAULT_ANALYZER_URL).rstrip("/")
        targets = [
            ("packaging_analyzer", f"{analyzer_base}/health"),
            ("film_library", "http://127.0.0.1:8765/"),
            ("openlist", f"{openlist_base}/ping"),
        ]
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))

        def _probe(pair: tuple[str, str]) -> tuple[str, dict]:
            name, url = pair
            try:
                req = urllib.request.Request(url, method="GET")
                with opener.open(req, timeout=1.2) as resp:
                    code = int(getattr(resp, "status", 200))
                    return name, {"online": 200 <= code < 400, "status": code, "url": url}
            except Exception as err:
                return name, {"online": False, "error": str(err)[:120], "url": url}

        services: dict[str, dict] = {
            "filmcraft": {"online": True, "status": 200, "release": self.server.release},
        }
        with ThreadPoolExecutor(max_workers=3) as pool:
            for name, info in pool.map(_probe, targets):
                services[name] = info
        return {
            "ok": True,
            "all_online": all(bool(s.get("online")) for s in services.values()),
            "release": self.server.release,
            "services": services,
        }

    def storage_api(self, path: str, query: dict[str, list[str]]):
        store: storage.Storage = self.server.storage
        projects_base = f"{STORAGE_API}/projects"
        files_base = f"{STORAGE_API}/files"
        proxies_base = f"{STORAGE_API}/proxies"

        if path == projects_base:
            if self.command in {"GET", "HEAD"}:
                return self.json({"status": "ok", "projects": store.list_projects()})
            if self.command == "POST":
                if self.headers.get_content_type() != "application/json":
                    raise gateway.Failure("请求类型须为 application/json。", 415)
                length = self.read_content_length(12_000)
                try:
                    body = json.loads(self.read_exact(length))
                except (UnicodeDecodeError, json.JSONDecodeError):
                    raise gateway.Failure("请求内容不是有效的 JSON。", 400) from None
                if not isinstance(body, dict):
                    raise gateway.Failure("请求内容必须是 JSON 对象。", 400)
                record = store.create_project(body.get("name") if isinstance(body.get("name"), str) else None)
                return self.json({"status": "ok", "project": record}, status=201)

        if path == f"{projects_base}/upload":
            if self.command == "HEAD":
                return self.upload_limit(storage.MAX_PROJECT_BYTES)
            if self.command == "POST":
                length = self.read_content_length(storage.MAX_PROJECT_BYTES)
                raw_name = (query.get("name") or [None])[0]
                data = self.read_exact(length)
                record = store.upload_project(raw_name, data)
                return self.json({"status": "ok", "project": record}, status=201)

        if path.startswith(f"{projects_base}/"):
            project_id = path.removeprefix(f"{projects_base}/")
            if "/" in project_id:
                raise gateway.Failure("找不到这个项目接口。", 404)
            if self.command in {"GET", "HEAD"}:
                record, data = store.read_project(project_id)
                if data is None:
                    self.send_response(204)
                    self.send_header("Cache-Control", "no-store")
                    self.send_header("X-Project-Id", record["id"])
                    self.send_header("X-Project-Name", quote(record["name"], safe=""))
                    self.send_header("X-Project-Virtual-Path", quote(record["virtual_path"], safe="/"))
                    self.end_headers()
                    return
                self.send_response(200)
                self.send_header("Content-Type", "application/json; charset=utf-8")
                self.send_header("Content-Length", str(len(data)))
                self.send_header("Cache-Control", "no-store")
                self.send_header("X-Project-Id", record["id"])
                self.send_header("X-Project-Name", quote(record["name"], safe=""))
                self.send_header("X-Project-Virtual-Path", quote(record["virtual_path"], safe="/"))
                self.end_headers()
                if self.command != "HEAD":
                    self.wfile.write(data)
                return
            if self.command == "PUT":
                length = self.read_content_length(storage.MAX_PROJECT_BYTES)
                raw_name = (query.get("name") or [None])[0]
                data = self.read_exact(length)
                record = store.save_project(project_id, data, name=raw_name)
                return self.json({"status": "ok", "project": record})
            if self.command == "DELETE":
                store.delete_project(project_id)
                return self.json({"status": "ok", "id": project_id})

        if path == files_base:
            if self.command == "HEAD":
                return self.upload_limit(store.max_upload_bytes)
            if self.command == "GET":
                return self.json({"status": "ok", "files": store.list_files()})
            if self.command == "POST":
                length = self.read_content_length(store.max_upload_bytes)
                raw_name = (query.get("name") or [None])[0]
                record = store.save_file_stream(raw_name, self.rfile, length)
                return self.json({"status": "ok", "file": record}, status=201)

        if path.startswith(f"{files_base}/") and self.command in {"GET", "HEAD"}:
            rest = path.removeprefix(f"{files_base}/")
            parts = rest.split("/", 1)
            file_id = parts[0]
            requested_name = unquote(parts[1]) if len(parts) == 2 and parts[1] else None
            file_path, actual_name, total = store.resolve_file(file_id, requested_name)
            return self.serve_stored_file(file_path, actual_name, total)

        if path == proxies_base and self.command in {"GET", "HEAD"}:
            return self.json({"status": "ok", "proxies": store.list_proxies()})

        if path.startswith(f"{proxies_base}/"):
            rest = path.removeprefix(f"{proxies_base}/")
            parts = rest.split("/", 1)
            file_id = parts[0]
            tail = parts[1] if len(parts) == 2 else ""
            if tail == "status" and self.command in {"GET", "HEAD"}:
                return self.json({"status": "ok", "proxy": store.get_proxy_status(file_id)})
            if tail == "ensure" and self.command == "POST":
                return self.json({"status": "ok", "proxy": store.ensure_proxy(file_id)})
            if self.command in {"GET", "HEAD"}:
                requested_name = unquote(tail) if tail else None
                proxy_path, actual_name, total = store.resolve_proxy(file_id, requested_name)
                return self.serve_stored_file(proxy_path, actual_name, total)

        raise gateway.Failure("找不到这个项目存储接口。", 404)

    def serve_stored_file(self, file_path: Path, filename: str, total: int):
        byte_range = self.headers.get("Range")
        start = 0
        end = total - 1 if total > 0 else 0
        status = 200
        if byte_range:
            try:
                start, end = parse_byte_range(byte_range, total)
            except ValueError:
                self.send_response(416)
                self.send_header("Content-Range", f"bytes */{total}")
                self.send_header("Content-Length", "0")
                self.send_header("Cache-Control", "no-store")
                self.end_headers()
                return
            status = 206
        length = (end - start + 1) if total > 0 else 0
        self.send_response(status)
        self.send_header("Content-Type", storage.guess_content_type(filename))
        self.send_header("Content-Length", str(length))
        self.send_header("Accept-Ranges", "bytes")
        # Never allow Chromium's HTTP disk cache to serve a cached whole-file HTTP 200
        # response (from background OPFS proxy pre-download) to subsequent Range requests,
        # which caused `fs.rs` to reject `HTTP 200` for `a > 0` as `MEDIA UNREADABLE`.
        self.send_header("Cache-Control", "private, no-store")
        self.send_header("Vary", "Range")
        if status == 206:
            self.send_header("Content-Range", f"bytes {start}-{end}/{total}")
        self.end_headers()
        if self.command == "HEAD" or length == 0:
            return
        with open(file_path, "rb") as handle:
            if start:
                handle.seek(start)
            remaining = length
            while remaining > 0:
                chunk = handle.read(min(remaining, storage.CHUNK_BYTES))
                if not chunk:
                    break
                self.wfile.write(chunk)
                remaining -= len(chunk)

    def api(self):
        split = urlsplit(self.path)
        path = split.path
        if path == "/api/health" and self.command in {"GET", "HEAD"}:
            return self.json({"status": "ok", "service": "filmcraft-majitv", "release": self.server.release})
        if path == "/api/v1/stack/health" and self.command in {"GET", "HEAD"}:
            return self.json(self.probe_stack_health())
        if path == STORAGE_API or path.startswith(f"{STORAGE_API}/"):
            return self.storage_api(path, parse_qs(split.query, keep_blank_values=False))
        if path == ANALYZER_API or path.startswith(f"{ANALYZER_API}/"):
            return self.packaging_analyzer_api(path)
        if path == API and self.command == "POST":
            if self.headers.get_content_type() != "application/json":
                raise gateway.Failure("请求类型须为 application/json。", 415)
            try:
                length = int(self.headers.get("Content-Length", "0"))
                if not 0 < length <= 12_000:
                    raise ValueError
                body = json.loads(self.rfile.read(length))
            except (OSError, ValueError):
                raise gateway.Failure("请求内容不是有效的 JSON。", 400) from None
            if isinstance(body, dict) and body.get("action") == "stock":
                body["project_id"] = os.environ.get("FILMCRAFT_AI_PROJECT_ID")
                body["editor_id"] = os.environ.get("FILMCRAFT_AI_EDITOR_ID")
            result = gateway.run_action(body)
            if body["action"] == "packaging":
                for card in result["cards"]:
                    preview = card.get("preview_url")
                    if preview:
                        reference = urlsplit(preview).path
                        if REFERENCE.fullmatch(reference):
                            card["preview_url"] = f"{API}/packaging{reference}"
            return self.json(result)
        if self.command in {"GET", "HEAD"}:
            job_prefix = f"{API}/jobs/"
            asset_prefix = f"{API}/media/"
            preview_prefix = f"{API}/packaging"
            if path.startswith(job_prefix) and gateway.JOB_ID.fullmatch(job_id := path.removeprefix(job_prefix)):
                result = gateway.video_status(job_id)
                if result["status"] == "ready":
                    result["media_url"] = f"{asset_prefix}{job_id}"
                return self.json(result)
            if path.startswith(asset_prefix) and gateway.JOB_ID.fullmatch(job_id := path.removeprefix(asset_prefix)):
                result = gateway.video_status(job_id)
                if result["status"] != "ready":
                    raise gateway.Failure("视频还在生成中。", 409)
                return self.stream_video(result["url"], allow_range=False)
            if path.startswith(preview_prefix) and REFERENCE.fullmatch(reference := path.removeprefix(preview_prefix)):
                base = os.environ.get("FILMCRAFT_PACKAGING_URL", "http://127.0.0.1:8765").rstrip("/")
                if not gateway.web_url(base, local=True):
                    raise gateway.Failure("请配置有效的栏目包装库地址。", 503)
                return self.stream_video(base + reference, allow_range=True)
        raise gateway.Failure("找不到这个 FilmCraft AI 接口。", 404)

    def packaging_analyzer_api(self, path: str):
        base = _analyzer_base_url()
        sub = path.removeprefix(ANALYZER_API)

        if sub == "/health" and self.command in {"GET", "HEAD"}:
            health = _probe_analyzer_health(base)
            if health is None:
                return self.json({"status": "offline", "upstream": base}, status=503)
            return self.json(health)

        if sub == "/analyze" and self.command == "POST":
            if self.headers.get_content_type() != "application/json":
                raise gateway.Failure("请求类型须为 application/json。", 415)
            length = self.read_content_length(ANALYZER_BODY_LIMIT)
            raw_body = self.read_exact(length)
            try:
                parsed = json.loads(raw_body.decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError):
                raise gateway.Failure("请求内容不是有效的 JSON。", 400) from None
            if not isinstance(parsed, dict) or not isinstance(parsed.get("text"), str) or not parsed["text"].strip():
                raise gateway.Failure("缺少可分析的字幕或口播文本。", 400)
            status, resp_bytes = self._forward_analyzer_post(base, raw_body)
            self.send_response(status)
            self.send_header("Content-Type", "application/json; charset=utf-8")
            self.send_header("Content-Length", str(len(resp_bytes)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            self.wfile.write(resp_bytes)
            return

        if sub == "/analyze-range" and self.command == "POST":
            if self.headers.get_content_type() != "application/json":
                raise gateway.Failure("请求类型须为 application/json。", 415)
            length = self.read_content_length(256 * 1024)
            raw_body = self.read_exact(length)
            try:
                parsed = json.loads(raw_body.decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError):
                raise gateway.Failure("请求内容不是有效的 JSON。", 400) from None
            if not isinstance(parsed, dict):
                raise gateway.Failure("请求内容必须是 JSON 对象。", 400)
            title = parsed.get("title") if isinstance(parsed.get("title"), str) and parsed.get("title").strip() else "FilmCraft 序列"
            save_flag = bool(parsed.get("save", True))
            range_start_ms = parsed.get("range_start_ms")
            range_end_ms = parsed.get("range_end_ms")
            segments = parsed.get("segments")
            srt_text = range_transcribe.transcribe_range(
                self.server.storage,
                segments,
                range_start_ms,
                range_end_ms,
            )
            analyze_payload = json.dumps(
                {"title": title, "text": srt_text, "is_srt": True, "save": save_flag},
                ensure_ascii=False,
            ).encode("utf-8")
            status, resp_bytes = self._forward_analyzer_post(base, analyze_payload)
            try:
                result_obj = json.loads(resp_bytes.decode("utf-8"))
                if isinstance(result_obj, dict):
                    result_obj["transcribed_srt"] = srt_text
                    resp_bytes = json.dumps(result_obj, ensure_ascii=False).encode("utf-8")
            except (UnicodeDecodeError, json.JSONDecodeError):
                pass
            self.send_response(status)
            self.send_header("Content-Type", "application/json; charset=utf-8")
            self.send_header("Content-Length", str(len(resp_bytes)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            self.wfile.write(resp_bytes)
            return

        if sub.startswith("/analyses/") and sub.endswith(".md") and self.command in {"GET", "HEAD"}:
            analysis_id = sub.removeprefix("/analyses/").removesuffix(".md")
            if not ANALYZER_ID.fullmatch(analysis_id):
                raise gateway.Failure("无效的分析记录编号。", 400)
            req = Request(f"{base}/api/analyses/{analysis_id}.md", method=self.command)
            try:
                with _direct_opener().open(req, timeout=20) as resp:
                    data = b"" if self.command == "HEAD" else resp.read()
            except HTTPError as exc:
                raise gateway.Failure(f"导出执行表失败（HTTP {exc.code}）。", 404 if exc.code == 404 else 502) from None
            except (URLError, OSError):
                raise gateway.Failure("无法连接 AI 剪辑与包装分析服务。", 502) from None
            self.send_response(200)
            self.send_header("Content-Type", "text/markdown; charset=utf-8")
            self.send_header("Content-Disposition", f'attachment; filename="ai-editing-advice-{analysis_id}.md"')
            self.send_header("Content-Length", str(len(data)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            if self.command != "HEAD":
                self.wfile.write(data)
            return

        if sub.startswith("/clip/") and sub.endswith(".mp4") and self.command in {"GET", "HEAD"}:
            case_id = sub.removeprefix("/clip/").removesuffix(".mp4")
            if not ANALYZER_ID.fullmatch(case_id):
                raise gateway.Failure("无效的参考片段编号。", 400)
            return self.stream_video(f"{base}/api/clip/{case_id}.mp4", allow_range=True)

        if sub == "/source-plan-load" and self.command == "POST":
            if self.headers.get_content_type() != "application/json":
                raise gateway.Failure("请求类型须为 application/json。", 415)
            length = self.read_content_length(64 * 1024)
            raw_body = self.read_exact(length)
            try:
                parsed = json.loads(raw_body.decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError):
                raise gateway.Failure("请求内容不是有效的 JSON。", 400) from None
            if not isinstance(parsed, dict):
                raise gateway.Failure("请求内容必须是 JSON 对象。", 400)
            project_id = parsed.get("project_id") if isinstance(parsed.get("project_id"), str) else ""
            cached = source_planner.load_project_source_plan(self.server.storage.projects_root, project_id)
            if cached is None:
                return self.json({"found": False})
            return self.json({"found": True, "plan": cached})

        if sub == "/source-plan" and self.command == "POST":
            if self.headers.get_content_type() != "application/json":
                raise gateway.Failure("请求类型须为 application/json。", 415)
            length = self.read_content_length(ANALYZER_BODY_LIMIT)
            raw_body = self.read_exact(length)
            try:
                parsed = json.loads(raw_body.decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError):
                raise gateway.Failure("请求内容不是有效的 JSON。", 400) from None
            if not isinstance(parsed, dict):
                raise gateway.Failure("请求内容必须是 JSON 对象。", 400)
            title = parsed.get("title") if isinstance(parsed.get("title"), str) and parsed.get("title").strip() else "FilmCraft 工程"
            project_id = parsed.get("project_id") if isinstance(parsed.get("project_id"), str) else ""
            mode = parsed.get("mode") if isinstance(parsed.get("mode"), str) else "fresh"
            focus_category = parsed.get("focus_category") if isinstance(parsed.get("focus_category"), str) else ""
            text = parsed.get("text") if isinstance(parsed.get("text"), str) else ""
            transcribed_srt = ""
            if not text.strip() and project_id:
                cached = source_planner.load_project_source_plan(self.server.storage.projects_root, project_id)
                if cached and isinstance(cached.get("transcribed_srt"), str) and cached["transcribed_srt"].strip():
                    transcribed_srt = cached["transcribed_srt"]
                    text = transcribed_srt
            if not text.strip():
                segments = parsed.get("segments")
                range_start_ms = parsed.get("range_start_ms")
                range_end_ms = parsed.get("range_end_ms")
                if not segments:
                    raise gateway.Failure("缺少可分析的整片口播文本或时间线素材时间戳。", 400)
                transcribed_srt = range_transcribe.transcribe_range(
                    self.server.storage,
                    segments,
                    range_start_ms,
                    range_end_ms,
                )
                text = transcribed_srt
            plan = source_planner.generate_source_plan(
                title,
                text,
                transcribed_srt=transcribed_srt,
                project_id=project_id,
                projects_dir=self.server.storage.projects_root,
                mode=mode,
                focus_category=focus_category,
            )
            return self.json(plan)

        if sub == "/source-candidates" and self.command == "POST":
            if self.headers.get_content_type() != "application/json":
                raise gateway.Failure("请求类型须为 application/json。", 415)
            length = self.read_content_length(64 * 1024)
            raw_body = self.read_exact(length)
            try:
                parsed = json.loads(raw_body.decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError):
                raise gateway.Failure("请求内容不是有效的 JSON。", 400) from None
            if not isinstance(parsed, dict):
                raise gateway.Failure("请求内容必须是 JSON 对象。", 400)
            query = parsed.get("query") if isinstance(parsed.get("query"), str) else ""
            limit = parsed.get("limit", 3)
            return self.json(project_media_ingest.search_candidates(self.server.storage, query, limit=limit))

        if sub == "/source-ingest" and self.command == "POST":
            if self.headers.get_content_type() != "application/json":
                raise gateway.Failure("请求类型须为 application/json。", 415)
            length = self.read_content_length(64 * 1024)
            raw_body = self.read_exact(length)
            try:
                parsed = json.loads(raw_body.decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError):
                raise gateway.Failure("请求内容不是有效的 JSON。", 400) from None
            if not isinstance(parsed, dict):
                raise gateway.Failure("请求内容必须是 JSON 对象。", 400)
            result = project_media_ingest.enqueue_project_ingest(
                self.server.storage,
                project_id=parsed.get("project_id") if isinstance(parsed.get("project_id"), str) else "",
                card_key=parsed.get("card_key") if isinstance(parsed.get("card_key"), str) else "",
                url=parsed.get("url") if isinstance(parsed.get("url"), str) else "",
                query=parsed.get("query") if isinstance(parsed.get("query"), str) else "",
                title=parsed.get("title") if isinstance(parsed.get("title"), str) else "",
                scenes_to_clip=parsed.get("scenes_to_clip") if isinstance(parsed.get("scenes_to_clip"), str) else "",
                category=parsed.get("category") if isinstance(parsed.get("category"), str) else "youtube_videos",
            )
            return self.json(result, 202)

        if sub == "/source-ingest-batch" and self.command == "POST":
            if self.headers.get_content_type() != "application/json":
                raise gateway.Failure("请求类型须为 application/json。", 415)
            length = self.read_content_length(256 * 1024)
            raw_body = self.read_exact(length)
            try:
                parsed = json.loads(raw_body.decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError):
                raise gateway.Failure("请求内容不是有效的 JSON。", 400) from None
            if not isinstance(parsed, dict):
                raise gateway.Failure("请求内容必须是 JSON 对象。", 400)
            result = project_media_ingest.enqueue_project_ingest_batch(
                self.server.storage,
                project_id=parsed.get("project_id") if isinstance(parsed.get("project_id"), str) else "",
                items=parsed.get("items") if isinstance(parsed.get("items"), list) else [],
            )
            return self.json(result, 202)

        if sub == "/source-ingest-status" and self.command in {"GET", "POST"}:
            project_id = ""
            if self.command == "POST":
                length = int(self.headers.get("Content-Length") or "0")
                if length > 0:
                    raw_body = self.read_exact(min(length, 64 * 1024))
                    try:
                        parsed = json.loads(raw_body.decode("utf-8"))
                        if isinstance(parsed, dict) and isinstance(parsed.get("project_id"), str):
                            project_id = parsed["project_id"]
                    except (UnicodeDecodeError, json.JSONDecodeError):
                        pass
            return self.json(project_media_ingest.list_project_ingest_jobs(project_id))

        if sub == "/source-promote-library" and self.command == "POST":
            if self.headers.get_content_type() != "application/json":
                raise gateway.Failure("请求类型须为 application/json。", 415)
            length = self.read_content_length(64 * 1024)
            raw_body = self.read_exact(length)
            try:
                parsed = json.loads(raw_body.decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError):
                raise gateway.Failure("请求内容不是有效的 JSON。", 400) from None
            if not isinstance(parsed, dict):
                raise gateway.Failure("请求内容必须是 JSON 对象。", 400)
            file_id = parsed.get("file_id") if isinstance(parsed.get("file_id"), str) else ""
            if not file_id:
                raise gateway.Failure("缺少要存入镜头库的文件标识。", 400)
            result = project_media_ingest.promote_to_film_library(
                self.server.storage,
                project_id=parsed.get("project_id") if isinstance(parsed.get("project_id"), str) else "",
                card_key=parsed.get("card_key") if isinstance(parsed.get("card_key"), str) else "",
                file_id=file_id,
                category=parsed.get("category") if isinstance(parsed.get("category"), str) else "youtube_videos",
            )
            return self.json(result)

        if sub == "/source-locate-clips" and self.command == "POST":
            parsed = self._read_json_dict(64 * 1024)
            file_id = parsed.get("file_id") if isinstance(parsed.get("file_id"), str) else ""
            if not file_id:
                raise gateway.Failure("缺少已导入素材的文件标识。", 400)
            try:
                result = clip_locator.locate_highlight_cues(
                    self.server.storage,
                    project_id=parsed.get("project_id") if isinstance(parsed.get("project_id"), str) else "",
                    card_key=parsed.get("card_key") if isinstance(parsed.get("card_key"), str) else "",
                    file_id=file_id,
                    title=parsed.get("title") if isinstance(parsed.get("title"), str) else "",
                    scenes_to_clip=parsed.get("scenes_to_clip") if isinstance(parsed.get("scenes_to_clip"), str) else "",
                    why=parsed.get("why") if isinstance(parsed.get("why"), str) else "",
                    max_cues=int(parsed.get("max_cues") or 5),
                )
            except ValueError as err:
                raise gateway.Failure(str(err), 400) from None
            return self.json(result)

        if sub == "/rough-cut-plan" and self.command == "POST":
            parsed = self._read_json_dict(512 * 1024)
            segments = parsed.get("segments") if isinstance(parsed.get("segments"), list) else []
            srt = parsed.get("srt") if isinstance(parsed.get("srt"), str) else ""
            if not segments and not srt.strip():
                raise gateway.Failure("时间轴上暂无可分析的音频片段或字幕。", 400)
            result = rough_cut.plan_rough_cut(
                self.server.storage,
                segments=segments,
                srt=srt,
                min_silence_sec=float(parsed.get("min_silence_sec") or 0.75),
                pad_sec=float(parsed.get("pad_sec") or 0.12),
                noise_db=float(parsed.get("noise_db") or -32.0),
            )
            return self.json(result)

        if sub == "/auto-broll-io" and self.command == "POST":
            parsed = self._read_json_dict(1024 * 1024)
            result = auto_broll.plan_auto_broll_for_io(
                self.server.storage,
                project_id=parsed.get("project_id") if isinstance(parsed.get("project_id"), str) else "",
                title=parsed.get("title") if isinstance(parsed.get("title"), str) else "",
                start_ms=int(parsed.get("start_ms") or 0),
                end_ms=int(parsed.get("end_ms") or 0),
                srt=parsed.get("srt") if isinstance(parsed.get("srt"), str) else "",
                segments=parsed.get("segments") if isinstance(parsed.get("segments"), list) else [],
                advice_sentences=parsed.get("advice_sentences") if isinstance(parsed.get("advice_sentences"), list) else [],
                occupied_v2=parsed.get("occupied_v2") if isinstance(parsed.get("occupied_v2"), list) else [],
                max_beats=int(parsed.get("max_beats") or 0),
            )
            return self.json(result)

        if sub == "/auto-package-io" and self.command == "POST":
            parsed = self._read_json_dict(1024 * 1024)
            raw_max = parsed.get("max_cues")
            max_cues = int(raw_max) if isinstance(raw_max, (int, float)) and int(raw_max) > 0 else None
            try:
                result = packaging_renderer.plan_and_render_auto_packaging(
                    self.server.storage,
                    project_id=parsed.get("project_id") if isinstance(parsed.get("project_id"), str) else "",
                    title=parsed.get("title") if isinstance(parsed.get("title"), str) else "",
                    start_ms=int(parsed.get("start_ms") or 0),
                    end_ms=int(parsed.get("end_ms") or 0),
                    style_id=parsed.get("style_id") if isinstance(parsed.get("style_id"), str) else "xiaolin_dark",
                    srt=parsed.get("srt") if isinstance(parsed.get("srt"), str) else "",
                    segments=parsed.get("segments") if isinstance(parsed.get("segments"), list) else [],
                    advice_sentences=parsed.get("advice_sentences") if isinstance(parsed.get("advice_sentences"), list) else [],
                    occupied_v2=parsed.get("occupied_v2") if isinstance(parsed.get("occupied_v2"), list) else [],
                    occupied_v3=parsed.get("occupied_v3") if isinstance(parsed.get("occupied_v3"), list) else [],
                    max_cues=max_cues,
                )
            except RuntimeError as err:
                raise gateway.Failure(str(err), 500) from None
            return self.json(result)

        if sub == "/sfx-generate" and self.command == "POST":
            parsed = self._read_json_dict(16 * 1024)
            preset = parsed.get("preset") if isinstance(parsed.get("preset"), str) else "whoosh"
            try:
                result = rough_cut.generate_sfx_asset(self.server.storage, preset=preset)
            except RuntimeError as err:
                raise gateway.Failure(str(err), 500) from None
            return self.json(result)

        if sub == "/storage-overview" and self.command == "POST":
            return self.json(self.server.storage.storage_stats())

        if sub == "/storage-cleanup" and self.command == "POST":
            parsed = self._read_json_dict(16 * 1024)
            include_proxies = bool(parsed.get("include_proxies", False))
            return self.json(self.server.storage.cleanup_unused(include_proxies=include_proxies))

        if sub == "/stack-health" and self.command in {"GET", "POST"}:
            return self.json(self.probe_stack_health())

        if sub == "/ia-search" and self.command == "POST":
            parsed = self._read_json_dict(64 * 1024)
            query = parsed.get("query") if isinstance(parsed.get("query"), str) else ""
            limit = parsed.get("limit", 3)
            return self.json(media_integrations.search_ia_videos(self.server.storage, query, limit=limit))

        if sub == "/ia-ingest" and self.command == "POST":
            parsed = self._read_json_dict(64 * 1024)
            result = media_integrations.enqueue_ia_ingest(
                self.server.storage,
                project_id=parsed.get("project_id") if isinstance(parsed.get("project_id"), str) else "",
                card_key=parsed.get("card_key") if isinstance(parsed.get("card_key"), str) else "",
                identifier=parsed.get("identifier") if isinstance(parsed.get("identifier"), str) else "",
                url=parsed.get("url") if isinstance(parsed.get("url"), str) else "",
                title=parsed.get("title") if isinstance(parsed.get("title"), str) else "",
            )
            return self.json(result, 202)

        if sub == "/watch-folder" and self.command == "POST":
            parsed = self._read_json_dict(64 * 1024)
            result = media_integrations.watch_folder_control(
                self.server.storage,
                action=parsed.get("action") if isinstance(parsed.get("action"), str) else "status",
                project_id=parsed.get("project_id") if isinstance(parsed.get("project_id"), str) else "",
                folder=parsed.get("folder") if isinstance(parsed.get("folder"), str) else "",
            )
            return self.json(result)

        if sub == "/library-shots-search" and self.command == "POST":
            parsed = self._read_json_dict(64 * 1024)
            query = parsed.get("query") if isinstance(parsed.get("query"), str) else ""
            film_filter = parsed.get("film") if isinstance(parsed.get("film"), str) else ""
            limit = parsed.get("limit", 5)
            return self.json(media_integrations.search_film_library_shots(query, film_filter=film_filter, limit=limit))

        if sub == "/library-shot-ingest" and self.command == "POST":
            parsed = self._read_json_dict(64 * 1024)
            result = media_integrations.ingest_library_shot(
                self.server.storage,
                shot_id=parsed.get("shot_id") if isinstance(parsed.get("shot_id"), str) else "",
                film=parsed.get("film") if isinstance(parsed.get("film"), str) else "",
                timecode=parsed.get("timecode") if isinstance(parsed.get("timecode"), str) else "",
            )
            return self.json(result)

        if sub == "/mcp-servers" and self.command in {"GET", "POST"}:
            if self.command == "POST":
                length = int(self.headers.get("Content-Length") or "0")
                if length > 0:
                    self.read_exact(min(length, 16 * 1024))
            return self.json(agent_mcp_bridge.list_mcp_servers())

        if sub == "/mcp-tools" and self.command == "POST":
            parsed = self._read_json_dict(64 * 1024)
            server_name = parsed.get("server") if isinstance(parsed.get("server"), str) else ""
            return self.json(agent_mcp_bridge.list_mcp_tools(server_name))

        if sub == "/mcp-call" and self.command == "POST":
            parsed = self._read_json_dict(256 * 1024)
            server_name = parsed.get("server") if isinstance(parsed.get("server"), str) else ""
            tool_name = parsed.get("tool") if isinstance(parsed.get("tool"), str) else ""
            arguments = parsed.get("arguments") if isinstance(parsed.get("arguments"), dict) else {}
            return self.json(agent_mcp_bridge.call_mcp_tool(server_name, tool_name, arguments))

        if sub == "/agent-dispatch" and self.command == "POST":
            parsed = self._read_json_dict(256 * 1024)
            result = agent_mcp_bridge.dispatch_agent_task(
                agent=parsed.get("agent") if isinstance(parsed.get("agent"), str) else "codex",
                prompt=parsed.get("prompt") if isinstance(parsed.get("prompt"), str) else "",
                project_context=parsed.get("project_context") if isinstance(parsed.get("project_context"), str) else "",
                project_id=parsed.get("project_id") if isinstance(parsed.get("project_id"), str) else "",
            )
            return self.json(result, 202)

        if sub == "/agent-tasks" and self.command in {"GET", "POST"}:
            project_id = ""
            if self.command == "POST":
                length = int(self.headers.get("Content-Length") or "0")
                if length > 0:
                    raw_body = self.read_exact(min(length, 64 * 1024))
                    try:
                        parsed = json.loads(raw_body.decode("utf-8"))
                        if isinstance(parsed, dict) and isinstance(parsed.get("project_id"), str):
                            project_id = parsed["project_id"]
                    except (UnicodeDecodeError, json.JSONDecodeError):
                        pass
            return self.json(agent_mcp_bridge.list_agent_tasks(project_id))

        if sub == "/torrent-search" and self.command == "POST":
            parsed = self._read_json_dict(64 * 1024)
            query = parsed.get("query") if isinstance(parsed.get("query"), str) else ""
            title = parsed.get("title") if isinstance(parsed.get("title"), str) else ""
            limit = parsed.get("limit", 6)
            return self.json(openlist_bridge.search_torrents_structured(query, limit=limit, title=title))

        if sub == "/openlist-status" and self.command in {"GET", "POST"}:
            if self.command == "POST":
                length = int(self.headers.get("Content-Length") or "0")
                if length > 0:
                    self.read_exact(min(length, 16 * 1024))
            return self.json(openlist_bridge.get_openlist_status(self.server.storage))

        if sub == "/openlist-config" and self.command == "POST":
            parsed = self._read_json_dict(64 * 1024)
            result = openlist_bridge.save_openlist_config(
                self.server.storage,
                url=parsed.get("url") if isinstance(parsed.get("url"), str) else "",
                username=parsed.get("username") if isinstance(parsed.get("username"), str) else "",
                password=parsed.get("password") if isinstance(parsed.get("password"), str) else "",
                token=parsed.get("token") if isinstance(parsed.get("token"), str) else "",
                target_path=parsed.get("target_path") if isinstance(parsed.get("target_path"), str) else "",
                tool=parsed.get("tool") if isinstance(parsed.get("tool"), str) else "",
            )
            return self.json(result)

        if sub == "/openlist-offline" and self.command == "POST":
            parsed = self._read_json_dict(64 * 1024)
            result = openlist_bridge.push_torrent_to_openlist(
                self.server.storage,
                torrent_id=parsed.get("torrent_id") if isinstance(parsed.get("torrent_id"), str) else "",
                magnet=parsed.get("magnet") if isinstance(parsed.get("magnet"), str) else "",
                target_path=parsed.get("target_path") if isinstance(parsed.get("target_path"), str) else "",
                tool=parsed.get("tool") if isinstance(parsed.get("tool"), str) else "",
            )
            return self.json(result)

        if sub == "/openlist-list" and self.command == "POST":
            parsed = self._read_json_dict(64 * 1024)
            path = parsed.get("path") if isinstance(parsed.get("path"), str) else ""
            return self.json(openlist_bridge.list_openlist_files(self.server.storage, path=path))

        if sub == "/openlist-pull" and self.command == "POST":
            parsed = self._read_json_dict(64 * 1024)
            result = openlist_bridge.enqueue_openlist_pull(
                self.server.storage,
                ol_path=parsed.get("path") if isinstance(parsed.get("path"), str) else "",
                destination=parsed.get("destination") if isinstance(parsed.get("destination"), str) else "library",
                project_id=parsed.get("project_id") if isinstance(parsed.get("project_id"), str) else "",
                card_key=parsed.get("card_key") if isinstance(parsed.get("card_key"), str) else "",
            )
            return self.json(result, 202)

        if sub == "/openlist-auto-ingest" and self.command == "POST":
            parsed = self._read_json_dict(64 * 1024)
            result = openlist_bridge.enqueue_openlist_auto_ingest(
                self.server.storage,
                project_id=parsed.get("project_id") if isinstance(parsed.get("project_id"), str) else "",
                card_key=parsed.get("card_key") if isinstance(parsed.get("card_key"), str) else "",
                category=parsed.get("category") if isinstance(parsed.get("category"), str) else "movies",
                query=parsed.get("query") if isinstance(parsed.get("query"), str) else "",
                title=parsed.get("title") if isinstance(parsed.get("title"), str) else "",
                torrent_id=parsed.get("torrent_id") if isinstance(parsed.get("torrent_id"), str) else "",
                magnet=parsed.get("magnet") if isinstance(parsed.get("magnet"), str) else "",
            )
            return self.json(result, 202)

        if sub == "/openlist-auto-ingest-batch" and self.command == "POST":
            parsed = self._read_json_dict(256 * 1024)
            result = openlist_bridge.enqueue_openlist_auto_ingest_batch(
                self.server.storage,
                project_id=parsed.get("project_id") if isinstance(parsed.get("project_id"), str) else "",
                items=parsed.get("items") if isinstance(parsed.get("items"), list) else [],
            )
            return self.json(result, 202)

        if sub == "/media-search" and self.command == "POST":
            if self.headers.get_content_type() != "application/json":
                raise gateway.Failure("请求类型须为 application/json。", 415)
            length = self.read_content_length(64 * 1024)
            raw_body = self.read_exact(length)
            try:
                parsed = json.loads(raw_body.decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError):
                raise gateway.Failure("请求内容不是有效的 JSON。", 400) from None
            if not isinstance(parsed, dict):
                raise gateway.Failure("请求内容必须是 JSON 对象。", 400)
            query = parsed.get("query") if isinstance(parsed.get("query"), str) else ""
            limit = parsed.get("limit", 5)
            return self.json(media_downloader.search_videos(query, limit=limit))

        if sub == "/media-download" and self.command == "POST":
            if self.headers.get_content_type() != "application/json":
                raise gateway.Failure("请求类型须为 application/json。", 415)
            length = self.read_content_length(64 * 1024)
            raw_body = self.read_exact(length)
            try:
                parsed = json.loads(raw_body.decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError):
                raise gateway.Failure("请求内容不是有效的 JSON。", 400) from None
            if not isinstance(parsed, dict):
                raise gateway.Failure("请求内容必须是 JSON 对象。", 400)
            url = parsed.get("url") if isinstance(parsed.get("url"), str) else ""
            title = parsed.get("title") if isinstance(parsed.get("title"), str) else ""
            category = parsed.get("category") if isinstance(parsed.get("category"), str) else ""
            return self.json(media_downloader.enqueue_download(url, title=title, category=category), 202)

        if sub == "/media-downloads" and self.command in {"GET", "POST"}:
            if self.command == "POST":
                length = int(self.headers.get("Content-Length") or "0")
                if length > 0:
                    self.read_exact(min(length, 16 * 1024))
            return self.json(media_downloader.list_downloads())

        if sub == "/media-cookies" and self.command == "POST":
            if self.headers.get_content_type() != "application/json":
                raise gateway.Failure("请求类型须为 application/json。", 415)
            length = self.read_content_length(512 * 1024)
            raw_body = self.read_exact(length)
            try:
                parsed = json.loads(raw_body.decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError):
                raise gateway.Failure("请求内容不是有效的 JSON。", 400) from None
            if not isinstance(parsed, dict):
                raise gateway.Failure("请求内容必须是 JSON 对象。", 400)
            action = str(parsed.get("action") or "").strip().lower()
            if action == "clear":
                return self.json(media_downloader.clear_cookies())
            if "cookies" in parsed and isinstance(parsed.get("cookies"), str):
                return self.json(media_downloader.save_cookies(parsed["cookies"]))
            return self.json(media_downloader.get_cookies_status())

        if sub == "/search-clip-assets" and self.command == "POST":
            if self.headers.get_content_type() != "application/json":
                raise gateway.Failure("请求类型须为 application/json。", 415)
            length = self.read_content_length(ANALYZER_BODY_LIMIT)
            raw_body = self.read_exact(length)
            try:
                parsed = json.loads(raw_body.decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError):
                raise gateway.Failure("请求内容不是有效的 JSON。", 400) from None
            if not isinstance(parsed, dict):
                raise gateway.Failure("请求内容必须是 JSON 对象。", 400)
            title = parsed.get("title") if isinstance(parsed.get("title"), str) and parsed.get("title").strip() else "FilmCraft 工程"
            clips = parsed.get("clips")
            shots_per_clip = parsed.get("shots_per_clip", 5)
            result = clip_asset_search.search_assets_for_clips(
                self.server.storage,
                title,
                clips,
                shots_per_clip=shots_per_clip,
            )
            return self.json(result)

        if sub.startswith("/source-plan/") and sub.endswith(".md") and self.command in {"GET", "HEAD"}:
            plan_id = sub.removeprefix("/source-plan/").removesuffix(".md")
            if not ANALYZER_ID.fullmatch(plan_id):
                raise gateway.Failure("无效的片单编号。", 400)
            plan = source_planner.get_cached_plan(plan_id)
            if plan is None:
                raise gateway.Failure("找不到该推荐片单，请重新生成。", 404)
            data = source_planner.render_source_plan_markdown(plan).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "text/markdown; charset=utf-8")
            self.send_header("Content-Disposition", f'attachment; filename="source-download-plan-{plan_id}.md"')
            self.send_header("Content-Length", str(len(data)))
            self.send_header("Cache-Control", "no-store")
            self.end_headers()
            if self.command != "HEAD":
                self.wfile.write(data)
            return

        if sub == "/film-library/status" and self.command in {"GET", "HEAD"}:
            return self.json(source_planner.fetch_local_film_library())

        raise gateway.Failure("找不到这个 AI 剪辑分析接口。", 404)

    def _read_json_dict(self, max_bytes: int) -> dict:
        if self.headers.get_content_type() != "application/json":
            raise gateway.Failure("请求类型须为 application/json。", 415)
        length = self.read_content_length(max_bytes)
        raw_body = self.read_exact(length)
        try:
            parsed = json.loads(raw_body.decode("utf-8"))
        except (UnicodeDecodeError, json.JSONDecodeError):
            raise gateway.Failure("请求内容不是有效的 JSON。", 400) from None
        if not isinstance(parsed, dict):
            raise gateway.Failure("请求内容必须是 JSON 对象。", 400)
        return parsed

    def _forward_analyzer_post(self, base: str, raw_body: bytes) -> tuple[int, bytes]:
        _ensure_analyzer_online(base)
        req = Request(
            f"{base}/api/analyze",
            data=raw_body,
            method="POST",
            headers={"Content-Type": "application/json; charset=utf-8"},
        )
        try:
            with _direct_opener().open(req, timeout=ANALYZER_TIMEOUT_SEC) as resp:
                return resp.status, resp.read()
        except HTTPError as exc:
            err_bytes = exc.read()
            try:
                err_obj = json.loads(err_bytes.decode("utf-8"))
                msg = err_obj.get("error") or err_obj.get("message") or f"分析服务返回 HTTP {exc.code}。"
            except (UnicodeDecodeError, json.JSONDecodeError, AttributeError):
                msg = f"分析服务返回 HTTP {exc.code}。"
            raise gateway.Failure(str(msg), exc.code if 400 <= exc.code < 500 else 502) from None
        except (URLError, OSError):
            raise gateway.Failure(f"无法连接 AI 剪辑与包装分析服务（{base}）。", 502) from None

    def stream_video(self, url, *, allow_range):
        headers = {}
        if allow_range and (byte_range := self.headers.get("Range")):
            if not RANGE.fullmatch(byte_range):
                raise gateway.Failure("不支持请求的字节范围。", 416)
            headers["Range"] = byte_range
        request = Request(url, method=self.command, headers=headers)
        try:
            upstream = _direct_opener().open(request, timeout=30)
        except HTTPError as exc:
            raise gateway.Failure(f"素材服务返回 HTTP {exc.code}。", 502) from None
        except (URLError, OSError):
            raise gateway.Failure("无法连接素材服务。", 502) from None
        with upstream:
            try:
                length = int(upstream.headers.get("Content-Length", "0"))
            except ValueError:
                length = 0
            if not 0 < length <= LIMIT:
                raise gateway.Failure("素材文件超出支持的大小。", 502)
            if upstream.headers.get_content_type() not in {"video/mp4", "application/octet-stream"}:
                raise gateway.Failure("素材服务未返回 MP4。", 502)
            self.send_response(upstream.status)
            self.send_header("Content-Type", "video/mp4")
            self.send_header("Content-Length", str(length))
            self.send_header("Cache-Control", "private, no-store")
            for key in ("Accept-Ranges", "Content-Range"):
                if value := upstream.headers.get(key):
                    self.send_header(key, value)
            self.end_headers()
            if self.command != "HEAD":
                remaining = length
                while remaining:
                    chunk = upstream.read(min(remaining, 256 * 1024))
                    if not chunk:
                        break
                    self.wfile.write(chunk)
                    remaining -= len(chunk)

    def serve(self):
        try:
            self.guard()
            if self.path.startswith("/api/"):
                return self.api()
            if self.command not in {"GET", "HEAD"}:
                raise gateway.Failure("找不到这个 FilmCraft 页面。", 404)
            return super().do_HEAD() if self.command == "HEAD" else super().do_GET()
        except gateway.Failure as exc:
            payload = {"status": "error", "message": exc.zh or str(exc)}
            if exc.status >= 500 and self.path.startswith(f"{API}/jobs/"):
                payload["retryable"] = True
            self.json(payload, exc.status)
        except (AttributeError, KeyError, TypeError, ValueError, OverflowError):
            self.json({"status": "error", "message": "供应商返回了不支持的响应，或服务配置有误。"}, 502)
        except (BrokenPipeError, ConnectionResetError, TimeoutError):
            pass

    do_GET = serve
    do_HEAD = serve
    do_POST = serve
    do_PUT = serve
    do_DELETE = serve


class MajitvHTTPServer(ThreadingHTTPServer):
    def server_close(self):
        store = getattr(self, "storage", None)
        if store is not None:
            store.close()
        super().server_close()


def build_server(
    *,
    release: Path,
    port: int,
    origin: str | None = None,
    projects_dir: str | Path | None = None,
    files_dir: str | Path | None = None,
    proxies_dir: str | Path | None = None,
    max_upload_mb: int = storage.DEFAULT_MAX_UPLOAD_MB,
    host: str = "127.0.0.1",
) -> ThreadingHTTPServer:
    resolved_release = release.resolve()
    www = resolved_release / "www"
    if not (www / "index.html").is_file():
        raise ValueError(f"missing static site at {www}")
    projects_root, files_root, proxies_root = storage.resolve_storage_dirs(resolved_release, projects_dir, files_dir, proxies_dir)
    local_origin = f"http://127.0.0.1:{port}"
    origins = {local_origin, f"http://localhost:{port}"}
    if origin:
        external = urlsplit(origin)
        if external.scheme != "https" or not external.hostname or external.username or external.password or external.path not in {"", "/"} or external.query or external.fragment:
            raise ValueError("--origin must be an HTTPS origin without credentials, query, or path")
        origins.add(origin.rstrip("/"))
    service = partial(Handler, directory=str(www))
    Handler.extensions_map = {
        **Handler.extensions_map,
        ".wasm": "application/wasm",
        ".js": "text/javascript",
        ".otf": "font/otf",
        ".ttf": "font/ttf",
        ".woff2": "font/woff2",
    }
    server = MajitvHTTPServer((host, port), service)
    actual_port = server.server_address[1]
    if port == 0:
        origins = {f"http://127.0.0.1:{actual_port}", f"http://localhost:{actual_port}"}
        if origin:
            origins.add(origin.rstrip("/"))
    server.allowed_origins = origins
    server.allowed_hosts = {urlsplit(value).netloc.lower() for value in origins}
    server.release = resolved_release.name
    server.storage = storage.Storage(projects_root, files_root, proxies_root, max_upload_bytes=max_upload_mb * 1024 * 1024)
    return server


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--host", default=os.environ.get("FILMCRAFT_WEB_HOST", "127.0.0.1"))
    parser.add_argument("--port", type=int, default=int(os.environ.get("FILMCRAFT_WEB_PORT", "8788")))
    parser.add_argument("--origin", default=os.environ.get("FILMCRAFT_WEB_ORIGIN"))
    parser.add_argument("--release", type=Path, default=Path(__file__).resolve().parent)
    parser.add_argument("--projects-dir", default=os.environ.get("FILMCRAFT_PROJECTS_DIR"))
    parser.add_argument("--files-dir", default=os.environ.get("FILMCRAFT_FILES_DIR"))
    parser.add_argument("--proxies-dir", default=os.environ.get("FILMCRAFT_PROXIES_DIR"))
    parser.add_argument("--max-upload-mb", type=int, default=int(os.environ.get("FILMCRAFT_MAX_UPLOAD_MB", str(storage.DEFAULT_MAX_UPLOAD_MB))))
    args = parser.parse_args()
    try:
        server = build_server(
            release=args.release,
            port=args.port,
            origin=args.origin,
            projects_dir=args.projects_dir,
            files_dir=args.files_dir,
            proxies_dir=args.proxies_dir,
            max_upload_mb=args.max_upload_mb,
            host=args.host,
        )
    except ValueError as exc:
        parser.error(str(exc))
    with server:
        origin = f"http://{args.host}:{server.server_address[1]}"
        print(f"FilmCraft MAJI TV is ready at {origin}/ ({server.release})", flush=True)
        print(f"Projects directory: {server.storage.projects_root}", flush=True)
        print(f"Files directory: {server.storage.files_root}", flush=True)
        print(f"Proxies directory: {server.storage.proxies_root}", flush=True)
        server.serve_forever()


if __name__ == "__main__":
    main()
