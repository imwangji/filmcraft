"""Serve a FilmCraft MAJI TV release, same-origin AI endpoints, and separated project/file storage."""

import argparse
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
from urllib.error import HTTPError, URLError
from urllib.parse import parse_qs, quote, unquote, urlsplit
from urllib.request import Request, build_opener

import gateway
import storage

API = "/api/v1/range-ai"
STORAGE_API = "/api/v1/storage"
REFERENCE = re.compile(r"/v1/shots/[A-Za-z0-9_-]{1,128}/reference\.mp4")
RANGE = re.compile(r"bytes=(?:\d{1,16}-\d{0,16}|-\d{1,16})")
LIMIT = 250 * 1024 * 1024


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
        self.send_header("Cache-Control", "private, max-age=3600")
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
        if path == STORAGE_API or path.startswith(f"{STORAGE_API}/"):
            return self.storage_api(path, parse_qs(split.query, keep_blank_values=False))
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

    def stream_video(self, url, *, allow_range):
        headers = {}
        if allow_range and (byte_range := self.headers.get("Range")):
            if not RANGE.fullmatch(byte_range):
                raise gateway.Failure("不支持请求的字节范围。", 416)
            headers["Range"] = byte_range
        request = Request(url, method=self.command, headers=headers)
        try:
            upstream = build_opener(gateway.NoRedirect()).open(request, timeout=30)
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
    Handler.extensions_map = {**Handler.extensions_map, ".wasm": "application/wasm", ".js": "text/javascript", ".otf": "font/otf"}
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
