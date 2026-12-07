import hashlib
import hmac
import ipaddress
import logging
import math
import os
import socket
import threading
import time
from logging.handlers import RotatingFileHandler
from pathlib import Path
from urllib.parse import urlencode, urlsplit

from flask import Flask, abort, jsonify, request, send_file
from werkzeug.exceptions import HTTPException

from analyzer import Analyzer, THUMBS, render_clip
from catalog import DATA, FILMS, LOG, Embeddings, Inbox, db, find_shot, initialize, now, search, settings
from faces import (
    FaceIndexer, bind_role, face_image, face_options, initialize_faces, matching_reference,
    matching_shots, project_roles,
)

APP = Path(__file__).resolve().parent
LOCAL_HOSTS = {"localhost", "127.0.0.1", "::1"}
MAX_CLIP_SECONDS = 120


def number(value, name, minimum, maximum, integer=False):
    try:
        result = int(value) if integer else float(value)
    except (ValueError, TypeError, OverflowError):
        abort(400, f"{name} 需要是数字")
    if not math.isfinite(result) or not minimum <= result <= maximum:
        abort(400, f"{name} 需在 {minimum} 到 {maximum} 之间")
    return result


def text_value(value, name, required=True):
    if not isinstance(value, str) or len(value.strip()) > 120 or (required and not value.strip()):
        abort(400, f"{name} 需要是 1 到 120 字的文本")
    return value.strip()


def addresses():
    try:
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as sock:
            try:
                sock.connect(("192.0.2.1", 9))
                preferred = sock.getsockname()[0]
            except OSError:
                preferred = ""
        candidates = {
            ip for ip in [preferred, *socket.gethostbyname_ex(socket.gethostname())[2]]
            if ip and not ip.startswith(("127.", "169.254.")) and (
                ipaddress.ip_address(ip).is_private or ipaddress.ip_address(ip) in ipaddress.ip_network("100.64.0.0/10")
            )
        }
        return sorted(candidates, key=lambda ip: (ip != preferred, not ip.startswith("192.168."), ip))
    except OSError:
        return []


def create_app(config, embeddings, wake=None, stop=None):
    app = Flask(__name__, static_folder=str(APP / "web"), static_url_path="/ui")
    key = config["api_key"]

    def local():
        try:
            return (ipaddress.ip_address(request.remote_addr).is_loopback
                    and urlsplit(request.host_url).hostname in LOCAL_HOSTS)
        except (ValueError, TypeError):
            return False

    def origin():
        return request.host_url.rstrip("/")

    def sign(path, query):
        message = f"{path}?{urlencode(sorted(query.items()))}"
        return hmac.new(key.encode(), message.encode(), hashlib.sha256).hexdigest()

    def signed_asset(path, **options):
        query = {name: str(value) for name, value in options.items()}
        query["expires"] = str(now() + 12 * 3600)
        query["sig"] = sign(path, query)
        return f"{origin()}{path}?{urlencode(query)}"

    def valid_asset():
        if not request.path.startswith("/media/"):
            return False
        query = request.args.to_dict()
        signature = query.pop("sig", "")
        try:
            expires = int(query.get("expires", "0"))
        except ValueError:
            return False
        return expires >= now() and hmac.compare_digest(signature, sign(request.path, query))

    @app.before_request
    def authorize():
        if local():
            if request.method == "POST":
                supplied = request.headers.get("Origin")
                if request.headers.get("Sec-Fetch-Site") == "cross-site" or (supplied and supplied != origin()):
                    abort(403, "请从素材库界面发起操作")
            return
        if request.path == "/" or request.path.startswith(("/ui/", "/api/local/")):
            abort(403, "管理界面只在素材库电脑上开放")
        if hmac.compare_digest(request.headers.get("Authorization", ""), "Bearer " + key) or valid_asset():
            return
        abort(401, "请提供 Authorization: Bearer <API key>")

    @app.after_request
    def headers(response):
        response.headers["X-Content-Type-Options"] = "nosniff"
        response.headers["Referrer-Policy"] = "no-referrer"
        response.headers["Content-Security-Policy"] = (
            "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; "
            "media-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'"
        )
        if request.path.startswith("/api/"):
            response.headers["Cache-Control"] = "no-store"
        return response

    @app.errorhandler(HTTPException)
    def http_error(error):
        return jsonify(error=error.description), error.code

    @app.errorhandler(Exception)
    def unexpected(error):
        LOG.exception("请求失败 %s", request.path)
        return jsonify(error="处理失败，可在 Data/library.log 查看详情"), 500

    def describe(row, score=None):
        shot_id = row["id"]
        duration = row["end"] - row["start"]
        length = round(min(duration, 12), 3)
        offset = round(max(0, (duration - length) / 2), 3)
        return {
            "id": shot_id,
            "film_id": row["film_id"],
            "film": row["title"],
            "source": row["path"],
            "number": row["ordinal"],
            "start": round(row["start"], 4),
            "end": round(row["end"], 4),
            "duration": round(duration, 4),
            "description": row["caption"],
            "tags": row["tags"].split("、") if row["tags"] else [],
            "dialogue": row["dialogue"],
            "score": score,
            "thumbnail_url": signed_asset(f"/media/{shot_id}/frame.jpg"),
            "clip_url": signed_asset(f"/media/{shot_id}/clip.mp4", offset=offset, length=length),
            "download_url": signed_asset(f"/media/{shot_id}/clip.mp4", quality="source", download=1),
            "clip_duration": length,
            "clip_start": round(row["start"] + offset, 4),
        }

    def describe_face(face_id):
        return {"id": face_id, "thumbnail_url": signed_asset(f"/media/faces/{face_id}.jpg")}

    @app.get("/")
    def index():
        return send_file(APP / "web" / "index.html", max_age=0)

    @app.get("/api/status")
    def status():
        with db() as sql:
            movies = sql.execute("""
                SELECT id, title, path, status, phase, duration, done, total, error, updated
                FROM films WHERE status!='missing'
                ORDER BY CASE status WHEN 'working' THEN 0 WHEN 'queued' THEN 1
                         WHEN 'failed' THEN 2 ELSE 3 END, updated DESC, path
            """).fetchall()
        films = [dict(row) for row in movies]
        ready = [film for film in films if film["status"] == "ready"]
        return jsonify(
            service="film-library", films=films, film_count=len(ready),
            shot_count=sum(film["total"] for film in ready),
            active=sum(film["status"] in {"queued", "working"} for film in films),
            failed=sum(film["status"] == "failed" for film in films),
        )

    @app.get("/api/search")
    def search_shots():
        q = request.args.get("q", "").strip()
        film = request.args.get("film", "").strip()
        if len(q) > 400 or len(film) > 250:
            abort(400, "查询太长")
        limit = number(request.args.get("limit", "12"), "limit", 1, 60, integer=True)
        minimum = number(request.args.get("min_seconds", "0"), "min_seconds", 0, 86400)
        maximum = number(request.args.get("max_seconds", "0"), "max_seconds", 0, 86400)
        if maximum and maximum < minimum:
            abort(400, "max_seconds 必须大于或等于 min_seconds")
        exclude = request.args.get("exclude", "").split(",")
        if len(exclude) > 200:
            abort(400, "最多排除 200 个镜头")
        project = text_value(request.args.get("project", ""), "项目", required=False)
        role = text_value(request.args.get("role", ""), "角色", required=False)
        reference = text_value(request.args.get("reference_face_id", ""), "参考人脸 ID", required=False)
        allowed = None
        if reference:
            try:
                allowed = matching_reference(reference)
            except LookupError as error:
                abort(404, str(error))
        elif role:
            if not project:
                abort(400, "按角色搜索时需要指定项目")
            try:
                allowed = matching_shots(project, role)
            except LookupError as error:
                abort(409, str(error))
        if allowed is not None and not allowed:
            return jsonify(query=q, count=0, shots=[])
        results = search(embeddings, q, film, limit, minimum, maximum, exclude, allowed)
        shots = []
        for row, score in results:
            shot = describe(row, score)
            if reference:
                face_id, similarity = allowed[row["id"]]
                shot["face_match"] = {**describe_face(face_id), "similarity": round(similarity, 4)}
            shots.append(shot)
        return jsonify(query=q, count=len(shots), shots=shots)

    @app.get("/api/shots/<shot_id>")
    def shot_details(shot_id):
        row = find_shot(shot_id)
        if not row:
            abort(404, "没有找到该镜头或片源已移走")
        indexed, ids = face_options(shot_id)
        return jsonify(**describe(row), faces_indexed=indexed, faces=[describe_face(face_id) for face_id in ids])

    @app.get("/api/casting")
    def casting():
        project = text_value(request.args.get("project"), "项目")
        return jsonify(roles=project_roles(project))

    @app.post("/api/casting")
    def cast():
        body = request.get_json(silent=True)
        if not isinstance(body, dict):
            abort(400, "需要 JSON 参数")
        project = text_value(body.get("project"), "项目")
        role = text_value(body.get("role"), "角色")
        face_id = text_value(body.get("face_id"), "人脸 ID")
        label = text_value(body.get("label", ""), "备注", required=False)
        try:
            return jsonify(bind_role(project, role, face_id, label))
        except ValueError as error:
            abort(409, str(error))
        except LookupError as error:
            abort(404, str(error))

    @app.get("/media/faces/<face_id>.jpg")
    def face_thumbnail(face_id):
        image = face_image(face_id)
        if not image:
            abort(404, "人脸样本不可用")
        return app.response_class(image, mimetype="image/jpeg")

    @app.get("/media/<shot_id>/frame.jpg")
    def thumbnail(shot_id):
        row = find_shot(shot_id)
        if not row:
            abort(404, "片源不可用")
        file = THUMBS / (row["id"] + ".jpg")
        if not file.is_file():
            abort(404, "关键帧文件不可用")
        return send_file(file, mimetype="image/jpeg", max_age=86400)

    @app.get("/media/<shot_id>/clip.mp4")
    def clip(shot_id):
        row = find_shot(shot_id)
        if not row:
            abort(404, "片源不可用")
        duration = row["end"] - row["start"]
        offset = number(request.args.get("offset", "0"), "offset", 0, duration)
        remaining = duration - offset
        if remaining < 0.04:
            abort(400, "起点超出镜头范围")
        quality = request.args.get("quality", "preview")
        if quality not in {"preview", "source"}:
            abort(400, "quality 必须为 preview 或 source")
        default_length = min(remaining, MAX_CLIP_SECONDS if quality == "source" else 12)
        length = number(request.args.get("length", default_length), "length", 0.04, MAX_CLIP_SECONDS)
        if length > remaining + 0.001:
            abort(400, "片段超出镜头范围")
        path = render_clip(row, row["start"] + offset, min(row["end"], row["start"] + offset + length), quality)
        if not find_shot(shot_id):
            abort(404, "片源已变更")
        return send_file(path, mimetype="video/mp4", conditional=True,
                         as_attachment=request.args.get("download") == "1",
                         download_name=f"{row['title'][:90]} - {row['ordinal']:04d}.mp4")

    @app.get("/api/local/info")
    def local_info():
        return jsonify(
            films=str(FILMS), home=str(FILMS.parent), api_key=key, api_base=origin(),
            lan=[f"http://{ip}:{config['port']}" for ip in addresses()] if config["listen"] == "0.0.0.0" else [],
        )

    @app.post("/api/local/open-films")
    def open_films():
        os.startfile(str(FILMS))
        return jsonify(ok=True)

    @app.post("/api/local/retry/<film_id>")
    def retry(film_id):
        with db() as sql:
            changed = sql.execute("""
                UPDATE films SET status='queued',phase='等待分析',error=NULL,attempts=0,retry_at=0,updated=?
                WHERE id=? AND status='failed'
            """, (now(), film_id)).rowcount
        if not changed:
            abort(409, "只有失败的影片可以手动重试")
        if wake:
            wake.set()
        return jsonify(ok=True)

    @app.post("/api/local/stop")
    def shutdown():
        if not stop:
            abort(409, "当前模式不能停止服务")
        threading.Timer(0.4, stop.set).start()
        return jsonify(ok=True)

    return app


def main():
    from waitress import create_server

    config = settings()
    handler = RotatingFileHandler(DATA / "library.log", maxBytes=2_000_000, backupCount=3, encoding="utf-8")
    handler.setFormatter(logging.Formatter("%(asctime)s %(levelname)s %(message)s"))
    logging.getLogger().addHandler(handler)
    logging.getLogger().setLevel(logging.INFO)
    stop = threading.Event()
    wake = threading.Event()
    embeddings = Embeddings()
    app = create_app(config, embeddings, wake, stop)
    server = create_server(app, host=config["listen"], port=config["port"], threads=10, expose_tracebacks=False)
    try:
        initialize()
        initialize_faces()
        inbox = Inbox(stop, wake)
        analyzer = Analyzer(embeddings, stop, wake)
        workers = [
            threading.Thread(target=inbox.run, daemon=True, name="inbox"),
            threading.Thread(target=analyzer.run, daemon=True, name="analyzer"),
            threading.Thread(target=FaceIndexer(stop).run, daemon=True, name="faces"),
        ]
        for worker in workers:
            worker.start()
        server_thread = threading.Thread(target=server.run, daemon=True, name="http")
        server_thread.start()
        LOG.info("素材库已启动 http://127.0.0.1:%d", config["port"])
        while not stop.wait(1) and server_thread.is_alive():
            pass
    except KeyboardInterrupt:
        pass
    finally:
        stop.set()
        wake.set()
        server.close()
        if "analyzer" in locals():
            analyzer.vision.close()
        LOG.info("素材库已停止")


if __name__ == "__main__":
    main()
