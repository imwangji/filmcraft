"""FilmCraft's internal HTTP gateway. Provider credentials stay on this host."""

import hashlib
import hmac
from html import unescape
import json
import math
import os
import re
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.error import HTTPError, URLError
from urllib.parse import urlencode, urlsplit
from urllib.request import HTTPRedirectHandler, Request, build_opener

ARK_TASKS = "https://ark.cn-beijing.volces.com/api/v3/contents/generations/tasks"
JOB_ID = re.compile(r"[A-Za-z0-9_-]{1,64}")
LOOPBACK = {"127.0.0.1", "localhost", "::1"}


class Failure(Exception):
    def __init__(self, message, status=502, *, zh=None):
        super().__init__(message)
        self.status = status
        self.zh = zh


class NoRedirect(HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, hdrs, newurl):
        return None


def configured(name):
    value = os.environ.get(name, "").strip()
    if not value:
        raise Failure(f"AI server setting {name} is missing.", 503, zh=f"AI 服务尚未配置 {name}。")
    return value


def web_url(value, *, local=False):
    if not isinstance(value, str) or any(ord(ch) <= 32 for ch in value):
        return None
    try:
        url = urlsplit(value)
        if not url.hostname or url.username or url.password:
            return None
        if url.scheme == "https" or (local and url.scheme == "http" and url.hostname in LOOPBACK):
            return value
    except ValueError:
        pass
    return None


def request(source, url, *, payload=None, headers=None):
    zh_source = {"Packaging library": "栏目包装库", "Ark": "火山方舟", "Brave Search": "Brave 搜索"}.get(source, source)
    headers = {"Accept": "application/json", **(headers or {})}
    data = None
    if payload is not None:
        headers["Content-Type"] = "application/json"
        data = json.dumps(payload, ensure_ascii=False).encode("utf-8")
    req = Request(url, data=data, headers=headers)
    try:
        with build_opener(NoRedirect()).open(req, timeout=20) as response:
            raw = response.read(4_194_305)
            if len(raw) > 4_194_304:
                raise Failure(f"{source} returned too much data.", zh=f"{zh_source}返回的数据过大。")
            result = json.loads(raw)
    except HTTPError as exc:
        if source == "Ark" and payload is not None and exc.code >= 500:
            raise Failure("Ark did not confirm submission. Check the provider console before submitting again.",
                          zh="火山方舟尚未确认提交。请先到火山方舟控制台核对，再提交。") from None
        raise Failure(f"{source} returned HTTP {exc.code}.", zh=f"{zh_source}返回 HTTP {exc.code}。") from None
    except (URLError, OSError, ValueError):
        if source == "Ark" and payload is not None:
            raise Failure("Ark did not confirm submission. Check the provider console before submitting again.",
                          zh="火山方舟尚未确认提交。请先到火山方舟控制台核对，再提交。") from None
        raise Failure(f"{source} did not return a usable response.", zh=f"{zh_source}未返回可用响应。") from None
    if not isinstance(result, dict):
        raise Failure(f"{source} returned an unsupported response.", zh=f"{zh_source}返回了不支持的响应格式。")
    return result


def clean(text):
    if not isinstance(text, str):
        return ""
    return unescape(re.sub(r"<[^>]*>", "", text)).strip()


def card(title, description=None, url=None, preview=None):
    return {
        "title": clean(title)[:300] or "Untitled",
        "description": clean(description)[:2600],
        "url": web_url(url, local=True),
        "preview_url": web_url(preview, local=True),
    }


def packaging(query):
    base = os.environ.get("FILMCRAFT_PACKAGING_URL", "http://127.0.0.1:8765").rstrip("/")
    preview_base = os.environ.get("FILMCRAFT_PACKAGING_PREVIEW_URL", base).rstrip("/")
    if not web_url(base, local=True) or not web_url(preview_base, local=True):
        raise Failure("Configure a valid URL for the packaging library.", 503, zh="请配置有效的栏目包装库地址。")
    result = request("Packaging library", f"{base}/v1/match", payload={"sentence": query})
    strong = set(result.get("strong_match_ids", []))
    primary = result.get("matches", [])
    if strong:
        primary = sorted(primary, key=lambda item: item.get("template_id") not in strong)
    cards = []
    for item in (primary[:5] + result.get("fallbacks", [])[:3]):
        preview = item.get("reference_video", {}).get("url", "")
        preview = f"{preview_base}{preview}" if preview.startswith("/v1/shots/") else None
        sequence = []
        for frame in item.get("storyboard", [])[:10]:
            cue = frame.get("timing", {}).get("phrase")
            action = frame.get("observed_action") or frame.get("label", "")
            if isinstance(cue, str) and cue:
                action = f"{cue} · {action}"
            if action:
                sequence.append(action)
        context = item.get("fallback", {}).get("use_when") or item.get("applicable_when", "")
        desc = "\n".join([context, *sequence]).strip()
        cards.append(card(item.get("name"), desc, preview=preview))
    return cards


def web(query):
    token = configured("BRAVE_SEARCH_API_KEY")
    params = urlencode({"q": query, "count": 8, "country": "ALL", "safesearch": "moderate"})
    result = request("Brave Search", f"https://api.search.brave.com/res/v1/web/search?{params}", headers={"X-Subscription-Token": token})
    return [card(item.get("title"), item.get("description"), item["url"]) for item in result.get("web", {}).get("results", []) if web_url(item.get("url"))]


def stock(query, project_id, editor_id):
    public_key = configured("STORYBLOCKS_API_KEY")
    secret_key = configured("STORYBLOCKS_API_SECRET")
    if not (project_id and editor_id):
        raise storyblocks_identity_error()
    path = "/api/v2/videos/search"
    expires = str(int(time.time()) + 120)
    signature = hmac.new((secret_key + expires).encode(), path.encode(), hashlib.sha256).hexdigest()
    params = urlencode({
        "APIKEY": public_key, "EXPIRES": expires, "HMAC": signature,
        "project_id": project_id, "user_id": editor_id, "keywords": query,
        "content_type": "footage,motionbackgrounds,templates", "results_per_page": 10, "safe_search": "true",
    })
    result = request("Storyblocks", f"https://api.storyblocks.com{path}?{params}")
    if not isinstance(result.get("results"), list):
        raise Failure("Storyblocks returned an unsupported search response.", zh="Storyblocks 返回了不支持的搜索结果格式。")
    cards = []
    for item in result["results"]:
        preview = item.get("preview_urls", {})
        if isinstance(preview, dict):
            preview = (preview.get("mp4") or preview.get("_720p") or preview.get("_480p") or preview.get("_360p")
                       or next((url for url in preview.values() if web_url(url)), None))
        if not isinstance(preview, str):
            preview = item.get("preview_url")
        details = item.get("details_url") or item.get("detail_url")
        if not web_url(details) and not web_url(preview):
            continue
        description = item.get("description") or item.get("content_type")
        if item.get("is_editorial") is True:
            description = f"Editorial use only. {description or ''}"
        cards.append(card(item.get("title"), description, details, preview))
    return cards


def ark_headers():
    return {"Authorization": f"Bearer {configured('FILMCRAFT_ARK_API_KEY')}"}


def storyblocks_identity_error():
    return Failure("Set FILMCRAFT_AI_PROJECT_ID and FILMCRAFT_AI_EDITOR_ID to real Storyblocks identifiers.", 400,
                   zh="请将 FILMCRAFT_AI_PROJECT_ID 和 FILMCRAFT_AI_EDITOR_ID 设为真实的 Storyblocks 项目和操作者标识。")


def video(query, extent):
    headers = ark_headers()
    model = configured("FILMCRAFT_ARK_MODEL")
    seconds = math.ceil(extent["end_seconds"] - extent["in_seconds"])
    maximum = int(os.environ.get("FILMCRAFT_ARK_MAX_SECONDS", "15"))
    if seconds > maximum:
        raise Failure(f"The selected range exceeds the configured {maximum}-second video limit.", 400,
                      zh=f"所选范围超过视频生成的 {maximum} 秒上限。")
    aspect = extent["width"] / extent["height"]
    ratios = {"16:9": 16 / 9, "4:3": 4 / 3, "1:1": 1, "3:4": 3 / 4, "9:16": 9 / 16, "21:9": 21 / 9}
    ratio = min(ratios, key=lambda label: abs(math.log(aspect / ratios[label])))
    payload = {
        "model": model, "content": [{"type": "text", "text": query}],
        "ratio": ratio, "duration": max(4, seconds), "resolution": "720p",
        "generate_audio": False, "watermark": True,
    }
    task = request("Ark", ARK_TASKS, payload=payload, headers=headers)
    job_id = task.get("id", "")
    if not isinstance(job_id, str) or not JOB_ID.fullmatch(job_id):
        raise Failure("Ark returned no usable job ID. Check the provider console before submitting again.",
                      zh="火山方舟未返回可用的任务编号。请先到火山方舟控制台核对，再提交。")
    return {"status": "running", "job_id": job_id}


def video_status(job_id):
    task = request("Ark", f"{ARK_TASKS}/{job_id}", headers=ark_headers())
    status = task.get("status")
    if status == "succeeded":
        url = web_url(task.get("content", {}).get("video_url"))
        if not url:
            raise Failure("Ark completed the job without a usable MP4 URL.", zh="火山方舟已完成任务，但未返回可用的 MP4 地址。")
        return {"status": "ready", "url": url}
    if status in {"queued", "running"}:
        return {"status": "running", "job_id": job_id}
    error = task.get("error")
    code = clean(error.get("code"))[:80] if isinstance(error, dict) else ""
    zh_status = {"failed": "失败", "cancelled": "已取消", "canceled": "已取消", "expired": "已过期"}.get(status, status or "未知")
    raise Failure(f"Video job {job_id} ended with status {status or 'unknown'}{f' ({code})' if code else ''}.", 422,
                  zh=f"视频任务 {job_id} 已结束，状态为{zh_status}{f'（{code}）' if code else ''}。")


def extent_from(body):
    extent = body.get("range")
    if not isinstance(extent, dict):
        raise Failure("The In/Out range is missing.", 400, zh="请先设置入点和出点。")
    start, end = (extent.get(field) for field in ("in_seconds", "end_seconds"))
    width, height = (extent.get(field) for field in ("width", "height"))
    if (type(start) not in (int, float) or type(end) not in (int, float) or not 0 <= start < end < 10_000_000
            or type(width) is not int or type(height) is not int or not 0 < width <= 32768 or not 0 < height <= 32768):
        raise Failure("The In/Out range is invalid.", 400, zh="入点和出点范围无效。")
    return extent


def run_action(body):
    if not isinstance(body, dict):
        raise Failure("Expected a JSON object.", 400, zh="请求须为 JSON 对象。")
    query = body.get("query")
    action = body.get("action")
    if not isinstance(query, str) or not query.strip() or len(query) > 500:
        raise Failure("Enter a request of 1 to 500 characters.", 400, zh="请输入 1 至 500 字。")
    query = query.strip()
    extent = extent_from(body)
    match action:
        case "packaging":
            cards = packaging(query)
        case "web":
            cards = web(query)
        case "stock":
            ids = [body.get(name) for name in ("project_id", "editor_id")]
            if any(not isinstance(value, str) or not 1 <= len(value.strip()) <= 128 for value in ids):
                raise storyblocks_identity_error()
            cards = stock(query, *(value.strip() for value in ids))
        case "video":
            return video(query, extent)
        case _:
            raise Failure("Unknown AI action.", 400, zh="不支持这个 AI 操作。")
    return {"status": "results", "cards": cards}


class Handler(BaseHTTPRequestHandler):
    server_version = "FilmCraftAI/1"

    def setup(self):
        self.request.settimeout(30)
        super().setup()

    def log_message(self, format, *args):
        pass

    def reply(self, status, body):
        data = json.dumps(body, ensure_ascii=False).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json; charset=utf-8")
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Cache-Control", "no-store")
        self.end_headers()
        self.wfile.write(data)

    def dispatch(self):
        token = self.server.token
        if token and not hmac.compare_digest(self.headers.get("Authorization", "").encode(), f"Bearer {token}".encode()):
            raise Failure("The FilmCraft AI server token is missing or invalid.", 401)
        if self.headers.get("Origin"):
            raise Failure("Use the FilmCraft desktop client or MCP adapter.", 403)
        if self.command == "GET" and self.path == "/health":
            return {"status": "ok", "service": "filmcraft-ai"}
        if self.command == "POST" and self.path == "/v1/range-ai":
            if self.headers.get_content_type() != "application/json":
                raise Failure("Expected application/json.", 415)
            try:
                length = int(self.headers.get("Content-Length", "0"))
                if not 0 < length <= 12_000:
                    raise ValueError
                body = json.loads(self.rfile.read(length))
            except (OSError, ValueError):
                raise Failure("Invalid JSON request body.", 400) from None
            return run_action(body)
        prefix = "/v1/range-ai/jobs/"
        if self.command == "GET" and self.path.startswith(prefix):
            job_id = self.path.removeprefix(prefix)
            if JOB_ID.fullmatch(job_id):
                return video_status(job_id)
        raise Failure("Unknown AI server route.", 404)

    def do_GET(self):
        try:
            result = self.dispatch()
            status = 200
        except Failure as exc:
            status, result = exc.status, {"status": "error", "message": str(exc)}
            if status >= 500 and self.command == "GET" and self.path.startswith("/v1/range-ai/jobs/"):
                result["retryable"] = True
        except (AttributeError, KeyError, TypeError, ValueError, OverflowError):
            status, result = 502, {"status": "error", "message": "The provider returned an unsupported response or the provider settings are invalid."}
        try:
            self.reply(status, result)
        except (BrokenPipeError, ConnectionResetError):
            pass

    do_POST = do_GET


def main():
    host = os.environ.get("FILMCRAFT_AI_BIND", "127.0.0.1")
    port = int(os.environ.get("FILMCRAFT_AI_PORT", "8875"))
    token = os.environ.get("FILMCRAFT_AI_TOKEN", "")
    if host not in {"127.0.0.1", "localhost"}:
        raise SystemExit("Bind the gateway to loopback and put your private HTTPS reverse proxy in front of it.")
    with ThreadingHTTPServer((host, port), Handler) as server:
        server.token = token
        print(f"FilmCraft AI gateway on http://{host}:{port}", flush=True)
        server.serve_forever()


if __name__ == "__main__":
    main()
