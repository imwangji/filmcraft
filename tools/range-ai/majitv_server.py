"""Serve a FilmCraft MAJI TV release and its same-origin AI endpoints."""

import argparse
from functools import partial
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
from urllib.error import HTTPError, URLError
from urllib.parse import urlsplit
from urllib.request import Request, build_opener

import gateway

API = "/api/v1/range-ai"
REFERENCE = re.compile(r"/v1/shots/[A-Za-z0-9_-]{1,128}/reference\.mp4")
RANGE = re.compile(r"bytes=(?:\d{1,16}-\d{0,16}|-\d{1,16})")
LIMIT = 250 * 1024 * 1024


class Handler(SimpleHTTPRequestHandler):
    def log_message(self, format, *args):
        pass

    def setup(self):
        self.request.settimeout(30)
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

    def guard(self):
        if self.headers.get("Host", "").lower() not in self.server.allowed_hosts:
            raise gateway.Failure("Unexpected host.", 421)
        if self.path.startswith("/api/"):
            origin = self.headers.get("Origin")
            if (origin and origin not in self.server.allowed_origins) or self.headers.get("Sec-Fetch-Site") == "cross-site":
                raise gateway.Failure("Use the AI tools from the FilmCraft site.", 403)

    def api(self):
        path = urlsplit(self.path).path
        if path == "/api/health" and self.command in {"GET", "HEAD"}:
            return self.json({"status": "ok", "service": "filmcraft-majitv", "release": self.server.release})
        if path == API and self.command == "POST":
            if self.headers.get_content_type() != "application/json":
                raise gateway.Failure("Expected application/json.", 415)
            try:
                length = int(self.headers.get("Content-Length", "0"))
                if not 0 < length <= 12_000:
                    raise ValueError
                body = json.loads(self.rfile.read(length))
            except (OSError, ValueError):
                raise gateway.Failure("Invalid JSON request body.", 400) from None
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
                    raise gateway.Failure("The video is still being generated.", 409)
                return self.stream_video(result["url"], allow_range=False)
            if path.startswith(preview_prefix) and REFERENCE.fullmatch(reference := path.removeprefix(preview_prefix)):
                base = os.environ.get("FILMCRAFT_PACKAGING_URL", "http://127.0.0.1:8765").rstrip("/")
                if not gateway.web_url(base, local=True):
                    raise gateway.Failure("Configure a valid packaging library URL.", 503)
                return self.stream_video(base + reference, allow_range=True)
        raise gateway.Failure("Unknown FilmCraft AI route.", 404)

    def stream_video(self, url, *, allow_range):
        headers = {}
        if allow_range and (byte_range := self.headers.get("Range")):
            if not RANGE.fullmatch(byte_range):
                raise gateway.Failure("Unsupported byte range.", 416)
            headers["Range"] = byte_range
        request = Request(url, method=self.command, headers=headers)
        try:
            upstream = build_opener(gateway.NoRedirect()).open(request, timeout=30)
        except HTTPError as exc:
            raise gateway.Failure(f"The media server returned HTTP {exc.code}.", 502) from None
        except (URLError, OSError):
            raise gateway.Failure("The media server could not be reached.", 502) from None
        with upstream:
            try:
                length = int(upstream.headers.get("Content-Length", "0"))
            except ValueError:
                length = 0
            if not 0 < length <= LIMIT:
                raise gateway.Failure("The media file is outside the supported size.", 502)
            if upstream.headers.get_content_type() not in {"video/mp4", "application/octet-stream"}:
                raise gateway.Failure("The media server did not return an MP4.", 502)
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
            if self.command == "POST":
                raise gateway.Failure("Unknown FilmCraft route.", 404)
            return super().do_HEAD() if self.command == "HEAD" else super().do_GET()
        except gateway.Failure as exc:
            payload = {"status": "error", "message": str(exc)}
            if exc.status >= 500 and self.path.startswith(f"{API}/jobs/"):
                payload["retryable"] = True
            self.json(payload, exc.status)
        except (AttributeError, KeyError, TypeError, ValueError, OverflowError):
            self.json({"status": "error", "message": "The provider returned an unsupported response or has invalid settings."}, 502)
        except (BrokenPipeError, ConnectionResetError, TimeoutError):
            pass

    do_GET = serve
    do_HEAD = serve
    do_POST = serve


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--port", type=int, default=int(os.environ.get("FILMCRAFT_WEB_PORT", "8788")))
    parser.add_argument("--origin", default=os.environ.get("FILMCRAFT_WEB_ORIGIN"))
    parser.add_argument("--release", type=Path, default=Path(__file__).resolve().parent)
    args = parser.parse_args()
    origin = f"http://127.0.0.1:{args.port}"
    origins = {origin, f"http://localhost:{args.port}"}
    if args.origin:
        external = urlsplit(args.origin)
        if external.scheme != "https" or not external.hostname or external.username or external.password or external.path not in {"", "/"} or external.query or external.fragment:
            parser.error("--origin must be an HTTPS origin without credentials, query, or path")
        origins.add(args.origin.rstrip("/"))
    www = args.release.resolve() / "www"
    if not (www / "index.html").is_file():
        parser.error(f"missing static site at {www}")
    service = partial(Handler, directory=str(www))
    Handler.extensions_map = {**Handler.extensions_map, ".wasm": "application/wasm", ".js": "text/javascript"}
    with ThreadingHTTPServer(("127.0.0.1", args.port), service) as server:
        server.allowed_origins = origins
        server.allowed_hosts = {urlsplit(value).netloc.lower() for value in origins}
        server.release = args.release.resolve().name
        print(f"FilmCraft MAJI TV is ready at {origin}/ ({server.release})", flush=True)
        server.serve_forever()


if __name__ == "__main__":
    main()
