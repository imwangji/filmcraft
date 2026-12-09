"""Tests for separated server storage and HTTP endpoints in FilmCraft MAJI TV."""

from http.client import HTTPConnection
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import threading
import time
import unittest
from urllib.parse import quote, unquote

import majitv_server
import storage

SAMPLE_FCPROJ = json.dumps(
    {
        "format": "filmcraft.project",
        "schema_version": 19,
        "generator": "FilmCraft test",
        "project": {"name": "示例工程", "items": {}},
    },
    ensure_ascii=False,
).encode("utf-8")


class SeparationTests(unittest.TestCase):
    def test_default_dirs_sit_outside_deployment_root(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "majitv-server"
            release = root / "app" / "releases" / "20261204-175000000Z-abcdef1"
            release.mkdir(parents=True)
            projects_dir, files_dir, proxies_dir = storage.resolve_storage_dirs(release)
            self.assertEqual(projects_dir, (root / "projects").resolve())
            self.assertEqual(files_dir, (root / "files").resolve())
            self.assertEqual(proxies_dir, (root / "proxies").resolve())
            self.assertTrue(projects_dir.is_dir())
            self.assertTrue(files_dir.is_dir())
            self.assertTrue(proxies_dir.is_dir())

    def test_rejects_storage_inside_deployment_or_nested(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "majitv-server"
            app = root / "app"
            release = app / "releases" / "20261204-175000000Z-abcdef1"
            release.mkdir(parents=True)
            with self.assertRaises(ValueError):
                storage.resolve_storage_dirs(release, projects_dir=app / "projects", files_dir=root / "files", proxies_dir=root / "proxies")
            with self.assertRaises(ValueError):
                storage.resolve_storage_dirs(release, projects_dir=root / "data", files_dir=root / "data" / "files", proxies_dir=root / "proxies")
            with self.assertRaises(ValueError):
                storage.resolve_storage_dirs(release, projects_dir=root / "projects", files_dir=root / "files", proxies_dir=root / "files" / "proxies")
            with self.assertRaises(ValueError):
                storage.resolve_storage_dirs(release, projects_dir=root / "shared", files_dir=root / "shared", proxies_dir=root / "proxies")


class ServerApiTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        root = Path(self.tmp.name) / "majitv-server"
        self.release = root / "app" / "releases" / "20261204-175000000Z-abcdef1"
        (self.release / "www").mkdir(parents=True)
        (self.release / "www" / "index.html").write_text("<!doctype html><title>test</title>", encoding="utf-8")
        self.projects_dir = root / "projects"
        self.files_dir = root / "files"
        self.proxies_dir = root / "proxies"
        self.server = majitv_server.build_server(
            release=self.release,
            port=0,
            projects_dir=self.projects_dir,
            files_dir=self.files_dir,
            proxies_dir=self.proxies_dir,
        )
        self.port = self.server.server_address[1]
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def tearDown(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=5)
        self.tmp.cleanup()

    def request(self, method: str, path: str, body: bytes | None = None, headers: dict | None = None):
        conn = HTTPConnection("127.0.0.1", self.port, timeout=10)
        hdrs = {"Host": f"127.0.0.1:{self.port}", "Origin": f"http://127.0.0.1:{self.port}"}
        if headers:
            hdrs.update(headers)
        conn.request(method, path, body=body, headers=hdrs)
        resp = conn.getresponse()
        data = resp.read()
        resp_headers = dict(resp.getheaders())
        conn.close()
        return resp.status, resp_headers, data

    def test_project_lifecycle_and_physical_separation(self):
        status, _, data = self.request("GET", "/api/v1/storage/projects")
        self.assertEqual(status, 200)
        self.assertEqual(json.loads(data)["projects"], [])

        # Create project
        status, _, data = self.request(
            "POST",
            "/api/v1/storage/projects",
            body=json.dumps({"name": "第一期正片"}).encode("utf-8"),
            headers={"Content-Type": "application/json"},
        )
        self.assertEqual(status, 201)
        project = json.loads(data)["project"]
        project_id = project["id"]
        self.assertEqual(project["name"], "第一期正片")
        self.assertTrue((self.projects_dir / project_id / "meta.json").is_file())
        self.assertEqual(list(self.files_dir.iterdir()), [])

        # Unsaved project returns 204 with metadata headers
        status, headers, _ = self.request("GET", f"/api/v1/storage/projects/{project_id}")
        self.assertEqual(status, 204)
        self.assertEqual(unquote(headers["X-Project-Name"]), "第一期正片")

        # Save .fcproj via PUT
        status, _, data = self.request(
            "PUT",
            f"/api/v1/storage/projects/{project_id}",
            body=SAMPLE_FCPROJ,
            headers={"Content-Type": "application/json; charset=utf-8"},
        )
        self.assertEqual(status, 200)
        self.assertTrue((self.projects_dir / project_id / "project.fcproj").is_file())

        # Read back saved project
        status, headers, data = self.request("GET", f"/api/v1/storage/projects/{project_id}")
        self.assertEqual(status, 200)
        self.assertEqual(data, SAMPLE_FCPROJ)
        self.assertTrue(unquote(headers["X-Project-Virtual-Path"]).startswith(f"/server-projects/{project_id}/"))

        # Upload existing .fcproj
        upload_url = f"/api/v1/storage/projects/upload?name={quote('外部导入.fcproj')}"
        status, _, data = self.request("POST", upload_url, body=SAMPLE_FCPROJ, headers={"Content-Type": "application/octet-stream"})
        self.assertEqual(status, 201)
        uploaded_id = json.loads(data)["project"]["id"]
        self.assertNotEqual(uploaded_id, project_id)

        # Reject invalid project payload
        status, _, _ = self.request("POST", upload_url, body=b"not json", headers={"Content-Type": "application/octet-stream"})
        self.assertEqual(status, 400)

        # Delete project
        status, _, _ = self.request("DELETE", f"/api/v1/storage/projects/{project_id}")
        self.assertEqual(status, 200)
        self.assertFalse((self.projects_dir / project_id).exists())

    def test_file_upload_and_range_streaming(self):
        payload = bytes(range(256)) * 400
        filename = "测试素材 clip.mp4"
        status, _, data = self.request(
            "POST",
            f"/api/v1/storage/files?name={quote(filename)}",
            body=payload,
            headers={"Content-Type": "application/octet-stream"},
        )
        self.assertEqual(status, 201)
        record = json.loads(data)["file"]
        file_id = record["id"]
        self.assertEqual(record["bytes"], len(payload))
        self.assertTrue((self.files_dir / file_id / filename).is_file())
        self.assertEqual(list(self.projects_dir.iterdir()), [])

        # List files
        status, _, data = self.request("GET", "/api/v1/storage/files")
        self.assertEqual(status, 200)
        listed = json.loads(data)["files"]
        self.assertEqual(len(listed), 1)
        self.assertEqual(listed[0]["path"], record["path"])

        # Range request (206 Partial Content)
        status, headers, chunk = self.request("GET", record["url"], headers={"Range": "bytes=100-199"})
        self.assertEqual(status, 206)
        self.assertEqual(headers["Content-Range"], f"bytes 100-199/{len(payload)}")
        self.assertEqual(chunk, payload[100:200])

        # Suffix range
        status, headers, tail = self.request("GET", record["url"], headers={"Range": "bytes=-32"})
        self.assertEqual(status, 206)
        self.assertEqual(tail, payload[-32:])

        # Out-of-bounds range
        status, _, _ = self.request("GET", record["url"], headers={"Range": f"bytes={len(payload) + 10}-"})
        self.assertEqual(status, 416)

        # Cross-site blocked
        status, _, _ = self.request("GET", "/api/v1/storage/projects", headers={"Sec-Fetch-Site": "cross-site"})
        self.assertEqual(status, 403)

    def test_upload_limits_can_be_checked_before_sending_a_file(self):
        self.server.storage.max_upload_bytes = 3 * 1024 * 1024
        for path, limit in (
            ("/api/v1/storage/files", self.server.storage.max_upload_bytes),
            ("/api/v1/storage/projects/upload", storage.MAX_PROJECT_BYTES),
        ):
            with self.subTest(path=path):
                status, headers, data = self.request("HEAD", path)
                self.assertEqual(status, 200)
                self.assertEqual(int(headers["X-FilmCraft-Max-Upload-Bytes"]), limit)
                self.assertEqual(data, b"")
                status, _, _ = self.request("POST", path, headers={"Content-Length": str(limit + 1)})
                self.assertEqual(status, 413)

    def test_video_upload_generates_720p_proxy_and_streams_range(self):
        ffmpeg = shutil.which("ffmpeg")
        ffprobe = shutil.which("ffprobe")
        if not ffmpeg or not ffprobe:
            self.skipTest("ffmpeg/ffprobe not installed")

        # Non-video upload skips proxy generation.
        status, _, data = self.request(
            "POST",
            f"/api/v1/storage/files?name={quote('voice.mp3')}",
            body=b"ID3" + b"\x00" * 128,
            headers={"Content-Type": "application/octet-stream"},
        )
        self.assertEqual(status, 201)
        audio_record = json.loads(data)["file"]
        self.assertEqual(audio_record["proxy"]["status"], "skipped")

        # Generate a 1-second 1920x1080 MP4 with audio to upload.
        sample_mp4 = Path(self.tmp.name) / "sample_1080p.mp4"
        subprocess.run(
            [
                ffmpeg,
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=1920x1080:rate=30:duration=1",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=1",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                str(sample_mp4),
            ],
            check=True,
        )
        payload = sample_mp4.read_bytes()
        status, _, data = self.request(
            "POST",
            f"/api/v1/storage/files?name={quote('片头素材.mp4')}",
            body=payload,
            headers={"Content-Type": "application/octet-stream"},
        )
        self.assertEqual(status, 201)
        record = json.loads(data)["file"]
        file_id = record["id"]
        self.assertIn(record["proxy"]["status"], {"queued", "running", "ready"})

        # Poll proxy status until ready.
        proxy_info = record["proxy"]
        deadline = time.monotonic() + 30.0
        while proxy_info.get("status") in {"queued", "running"} and time.monotonic() < deadline:
            time.sleep(0.2)
            status, _, body = self.request("GET", f"/api/v1/storage/proxies/{file_id}/status")
            self.assertEqual(status, 200)
            proxy_info = json.loads(body)["proxy"]

        self.assertEqual(proxy_info["status"], "ready", f"proxy failed: {proxy_info}")
        self.assertGreater(proxy_info["bytes"], 0)
        proxy_file = self.proxies_dir / file_id / proxy_info["name"]
        self.assertTrue(proxy_file.is_file())

        # Verify 720p dimensions, no B-frames, yuv420p.
        probed = json.loads(
            subprocess.check_output(
                [ffprobe, "-v", "error", "-print_format", "json", "-show_streams", str(proxy_file)],
                text=True,
            )
        )
        vstream = next(s for s in probed["streams"] if s["codec_type"] == "video")
        self.assertEqual(vstream["width"], 1280)
        self.assertEqual(vstream["height"], 720)
        self.assertEqual(vstream["pix_fmt"], "yuv420p")
        self.assertEqual(vstream.get("has_b_frames", 0), 0)

        # Verify Range streaming on proxy endpoint.
        status, headers, chunk = self.request("GET", proxy_info["url"], headers={"Range": "bytes=0-15"})
        self.assertEqual(status, 206)
        self.assertEqual(len(chunk), 16)
        self.assertEqual(chunk[4:8], b"ftyp")
        self.assertTrue(headers["Content-Range"].startswith("bytes 0-15/"))

    def test_proxy_ffmpeg_args_use_tight_scrub_gop_and_zero_bframes(self):
        import proxies

        for fps, expected_gop in ((24.0, "12"), (30.0, "15"), (60.0, "15")):
            for use_nvenc in (False, True):
                args = proxies.build_ffmpeg_args(
                    "ffmpeg",
                    Path("in.mp4"),
                    Path("out.mp4"),
                    {"fps": fps, "has_audio": True},
                    use_nvenc=use_nvenc,
                )
                self.assertEqual(args[args.index("-g") + 1], expected_gop)
                self.assertEqual(args[args.index("-bf") + 1], "0")

    def test_packaging_analyzer_proxy_forwards_health_analyze_markdown_and_clip_range(self):
        from http.server import BaseHTTPRequestHandler, HTTPServer

        sample_mp4 = b"\x00\x00\x00\x18ftypmp42" + b"\x11" * 100
        seen_bodies: list[dict] = []

        class MockAnalyzer(BaseHTTPRequestHandler):
            def log_message(self, fmt, *args):
                pass

            def do_GET(self):
                if self.path == "/health":
                    body = json.dumps({"status": "ok", "service": "ai-editing-packaging-analyzer"}).encode("utf-8")
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                    return
                if self.path == "/api/analyses/demo-1.md":
                    body = "# AI 剪辑执行表\n".encode("utf-8")
                    self.send_response(200)
                    self.send_header("Content-Type", "text/markdown; charset=utf-8")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                    return
                if self.path == "/api/clip/case_01.mp4":
                    rng = self.headers.get("Range")
                    if rng == "bytes=0-15":
                        chunk = sample_mp4[:16]
                        self.send_response(206)
                        self.send_header("Content-Type", "video/mp4")
                        self.send_header("Accept-Ranges", "bytes")
                        self.send_header("Content-Range", f"bytes 0-15/{len(sample_mp4)}")
                        self.send_header("Content-Length", str(len(chunk)))
                        self.end_headers()
                        self.wfile.write(chunk)
                        return
                    self.send_response(200)
                    self.send_header("Content-Type", "video/mp4")
                    self.send_header("Content-Length", str(len(sample_mp4)))
                    self.end_headers()
                    self.wfile.write(sample_mp4)
                    return
                self.send_error(404)

            def do_POST(self):
                if self.path == "/api/analyze":
                    n = int(self.headers.get("Content-Length", "0"))
                    payload = json.loads(self.rfile.read(n).decode("utf-8"))
                    seen_bodies.append(payload)
                    resp = {
                        "analysis_id": "demo-1",
                        "title": payload.get("title", ""),
                        "summary": {"total_sentences": 1, "action_sentences": 1, "breather_sentences": 0, "action_ratio": 1.0},
                        "sentences": [
                            {
                                "index": 1,
                                "sentence_id": "S0001",
                                "start_ms": 0,
                                "end_ms": 4000,
                                "text": "测试口播",
                                "needs_action": True,
                                "primary_technique": "host_punch_in",
                                "primary_label": "主播推近放大",
                                "primary_short": "推近放大",
                                "primary_color": "#f59e0b",
                                "editor_action": "推近 120%",
                            }
                        ],
                    }
                    body = json.dumps(resp, ensure_ascii=False).encode("utf-8")
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json; charset=utf-8")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                    return
                self.send_error(404)

        mock = HTTPServer(("127.0.0.1", 0), MockAnalyzer)
        mock_thread = threading.Thread(target=mock.serve_forever, daemon=True)
        mock_thread.start()
        prev_url = os.environ.get("FILMCRAFT_PACKAGING_ANALYZER_URL")
        os.environ["FILMCRAFT_PACKAGING_ANALYZER_URL"] = f"http://127.0.0.1:{mock.server_address[1]}"
        try:
            status, _, data = self.request("GET", "/api/v1/packaging-analyzer/health")
            self.assertEqual(status, 200)
            self.assertEqual(json.loads(data)["status"], "ok")

            req_body = json.dumps({"title": "测试工程", "text": "1\n00:00:00,000 --> 00:00:04,000\n测试口播\n", "is_srt": True, "save": True}).encode("utf-8")
            status, _, data = self.request("POST", "/api/v1/packaging-analyzer/analyze", body=req_body, headers={"Content-Type": "application/json"})
            self.assertEqual(status, 200)
            analyzed = json.loads(data)
            self.assertEqual(analyzed["analysis_id"], "demo-1")
            self.assertEqual(analyzed["sentences"][0]["primary_technique"], "host_punch_in")
            self.assertEqual(len(seen_bodies), 1)

            status, headers, md = self.request("GET", "/api/v1/packaging-analyzer/analyses/demo-1.md")
            self.assertEqual(status, 200)
            self.assertIn("text/markdown", headers["Content-Type"])
            self.assertIn("AI 剪辑执行表", md.decode("utf-8"))

            status, headers, chunk = self.request("GET", "/api/v1/packaging-analyzer/clip/case_01.mp4", headers={"Range": "bytes=0-15"})
            self.assertEqual(status, 206)
            self.assertEqual(chunk, sample_mp4[:16])
            self.assertTrue(headers["Content-Range"].startswith("bytes 0-15/"))
        finally:
            if prev_url is None:
                os.environ.pop("FILMCRAFT_PACKAGING_ANALYZER_URL", None)
            else:
                os.environ["FILMCRAFT_PACKAGING_ANALYZER_URL"] = prev_url
            mock.shutdown()
            mock.server_close()
            mock_thread.join(timeout=3)

    def test_analyze_range_cuts_server_file_by_timestamps_and_forwards_srt(self):
        from http.server import BaseHTTPRequestHandler, HTTPServer
        from unittest import mock as umock
        import range_transcribe

        ffmpeg = shutil.which("ffmpeg")
        if not ffmpeg:
            self.skipTest("ffmpeg is not available")

        # Generate a 3-second synthetic MP4 with audio and upload it to server storage.
        src = Path(self.tmp.name) / "talk.mp4"
        subprocess.run(
            [
                ffmpeg,
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=3:size=320x180:rate=24",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=3",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                str(src),
            ],
            check=True,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        status, _, uploaded_raw = self.request("POST", "/api/v1/storage/files?name=talk.mp4", body=src.read_bytes())
        self.assertEqual(status, 201)
        file_id = json.loads(uploaded_raw)["file"]["id"]

        seen_payloads = []

        class MockAnalyzer(BaseHTTPRequestHandler):
            def log_message(self, format, *args):
                pass

            def do_GET(self):
                if self.path == "/health":
                    body = json.dumps({"status": "ok"}).encode("utf-8")
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                    return
                self.send_error(404)

            def do_POST(self):
                if self.path == "/api/analyze":
                    n = int(self.headers.get("Content-Length", "0"))
                    payload = json.loads(self.rfile.read(n).decode("utf-8"))
                    seen_payloads.append(payload)
                    body = json.dumps({
                        "analysis_id": "range-demo",
                        "title": payload["title"],
                        "input_format": "srt",
                        "summary": {"total_sentences": 1, "action_sentences": 1, "breather_sentences": 0},
                        "sentences": [{"index": 1, "start_ms": 10000, "end_ms": 12000, "text": "自动识别的口播", "needs_action": True, "primary_technique": "host_punch_in", "primary_short": "推近放大", "primary_color": "#f59e0b"}],
                    }, ensure_ascii=False).encode("utf-8")
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json; charset=utf-8")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                    return
                self.send_error(404)

        mock_srv = HTTPServer(("127.0.0.1", 0), MockAnalyzer)
        mock_thread = threading.Thread(target=mock_srv.serve_forever, daemon=True)
        mock_thread.start()
        prev_url = os.environ.get("FILMCRAFT_PACKAGING_ANALYZER_URL")
        os.environ["FILMCRAFT_PACKAGING_ANALYZER_URL"] = f"http://127.0.0.1:{mock_srv.server_address[1]}"
        try:
            # Verify timestamp-offset SRT formatting and ffmpeg audio extraction with mocked Whisper output.
            def fake_transcribe(wav_path: Path, range_start_ms: int) -> str:
                self.assertTrue(wav_path.is_file())
                self.assertGreater(wav_path.stat().st_size, 1000)
                return f"1\n{range_transcribe.format_srt_timestamp(range_start_ms)} --> {range_transcribe.format_srt_timestamp(range_start_ms + 2000)}\n自动识别的口播\n"

            with umock.patch.object(range_transcribe, "transcribe_wav_to_srt", side_effect=fake_transcribe):
                req_body = json.dumps({
                    "title": "自动语音识别测试",
                    "range_start_ms": 10000,
                    "range_end_ms": 12000,
                    "save": False,
                    "segments": [{
                        "file_id": file_id,
                        "media_path": f"/server-files/{file_id}/talk.mp4",
                        "source_in_sec": 0.5,
                        "duration_sec": 2.0,
                        "timeline_offset_sec": 0.0,
                        "speed": 1.0,
                    }],
                }, ensure_ascii=False).encode("utf-8")
                status, _, data = self.request("POST", "/api/v1/packaging-analyzer/analyze-range", body=req_body, headers={"Content-Type": "application/json"})
                self.assertEqual(status, 200)
                analyzed = json.loads(data)
                self.assertEqual(analyzed["analysis_id"], "range-demo")
                self.assertIn("00:00:10,000 --> 00:00:12,000", analyzed["transcribed_srt"])
                self.assertEqual(len(seen_payloads), 1)
                self.assertTrue(seen_payloads[0]["is_srt"])

            # Invalid file_id must be rejected cleanly.
            bad_body = json.dumps({
                "range_start_ms": 0,
                "range_end_ms": 2000,
                "segments": [{"file_id": "../escape", "source_in_sec": 0.0, "duration_sec": 2.0, "timeline_offset_sec": 0.0, "speed": 1.0}],
            }).encode("utf-8")
            status, _, _ = self.request("POST", "/api/v1/packaging-analyzer/analyze-range", body=bad_body, headers={"Content-Type": "application/json"})
            self.assertEqual(status, 400)
        finally:
            if prev_url is None:
                os.environ.pop("FILMCRAFT_PACKAGING_ANALYZER_URL", None)
            else:
                os.environ["FILMCRAFT_PACKAGING_ANALYZER_URL"] = prev_url
            mock_srv.shutdown()
            mock_srv.server_close()
            mock_thread.join(timeout=3)

    def test_source_plan_matches_local_film_library_and_exports_markdown(self):
        from unittest import mock as umock
        import source_planner

        fake_lib = {
            "online": True,
            "url": "http://127.0.0.1:8765",
            "films_dir": r"Z:\FilmLibrary\Films",
            "film_count": 2,
            "films": ["神探伽利略2/Ep01.mp4", "BBC The Cell/The.Cell.2009.1080p.mp4"],
        }
        fake_llm = {
            "core_themes": ["细胞衰老", "AI 生物计算"],
            "editor_note": "优先下载 BBC《细胞》与《超体》，即可覆盖前 5 分钟核心视觉空镜。",
            "movies": [
                {
                    "title": "《超体》(Lucy)",
                    "subtitle": "2014 · 科幻",
                    "priority": "must",
                    "covered_timecodes": ["00:00:00", "00:01:20"],
                    "scenes_to_clip": "细胞分裂加速、大脑神经网络发光",
                    "why": "极具视觉冲击力地呈现人类进化与永生概念",
                    "search_query": "Lucy 2014 1080p",
                }
            ],
            "documentaries": [
                {
                    "title": "《细胞》(The Cell)",
                    "subtitle": "BBC · 2009",
                    "priority": "must",
                    "covered_timecodes": ["00:00:15", "00:02:10"],
                    "scenes_to_clip": "显微镜下细胞分裂延时摄影",
                    "why": "权威科普画面，贴合细胞再生讲解",
                    "search_query": "BBC The Cell documentary",
                }
            ],
            "youtube_videos": [
                {
                    "title": "Why Age? Should We End Aging Forever? — Kurzgesagt",
                    "subtitle": "Kurzgesagt · 科普动画",
                    "priority": "recommended",
                    "covered_timecodes": ["00:00:29"],
                    "scenes_to_clip": "衰老机制信息图动画",
                    "why": "高质量科普动画参考",
                    "search_query": "Kurzgesagt end aging forever",
                }
            ],
            "interviews_talks": [
                {
                    "title": "David Sinclair: Why We Age and Why We Don't Have To",
                    "subtitle": "Harvard Medical School · 访谈",
                    "priority": "must",
                    "covered_timecodes": ["00:03:00"],
                    "scenes_to_clip": "科学家讲解表观遗传重编程",
                    "why": "直接支撑抗衰前沿研究背书",
                    "search_query": "David Sinclair aging interview",
                }
            ],
        }

        with umock.patch.object(source_planner, "fetch_local_film_library", return_value=fake_lib), umock.patch.object(
            source_planner, "_call_llm_for_plan", return_value=(fake_llm, "gemini/mock")
        ):
            req_body = json.dumps(
                {"title": "AI永生", "text": "1\n00:00:00,000 --> 00:00:29,000\n人们都说衰老无可避免\n", "is_srt": True},
                ensure_ascii=False,
            ).encode("utf-8")
            status, _, data = self.request("POST", "/api/v1/packaging-analyzer/source-plan", body=req_body, headers={"Content-Type": "application/json"})
            self.assertEqual(status, 200)
            plan = json.loads(data)
            self.assertEqual(plan["summary"]["total_recommended"], 4)
            self.assertEqual(plan["summary"]["in_library_count"], 1)
            self.assertEqual(plan["summary"]["to_download_count"], 3)
            self.assertTrue(plan["documentaries"][0]["in_local_library"])
            self.assertFalse(plan["movies"][0]["in_local_library"])

            plan_id = plan["plan_id"]
            status, headers, md_bytes = self.request("GET", f"/api/v1/packaging-analyzer/source-plan/{plan_id}.md")
            self.assertEqual(status, 200)
            self.assertIn("text/markdown", headers["Content-Type"])
            md_text = md_bytes.decode("utf-8")
            self.assertIn("整片素材下载片单", md_text)
            self.assertIn("《超体》(Lucy)", md_text)
            self.assertIn("已在镜头库", md_text)

    def test_packaging_health_probe_tolerates_slow_upstream_health_over_1_5s(self):
        from http.server import BaseHTTPRequestHandler, HTTPServer

        class SlowHealthAnalyzer(BaseHTTPRequestHandler):
            def log_message(self, fmt, *args):
                pass

            def do_GET(self):
                if self.path == "/health":
                    time.sleep(1.7)
                    body = json.dumps({"status": "ok", "local_8765": "offline"}).encode("utf-8")
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                    return
                self.send_error(404)

        mock = HTTPServer(("127.0.0.1", 0), SlowHealthAnalyzer)
        mock_thread = threading.Thread(target=mock.serve_forever, daemon=True)
        mock_thread.start()
        prev_url = os.environ.get("FILMCRAFT_PACKAGING_ANALYZER_URL")
        os.environ["FILMCRAFT_PACKAGING_ANALYZER_URL"] = f"http://127.0.0.1:{mock.server_address[1]}"
        try:
            status, _, data = self.request("GET", "/api/v1/packaging-analyzer/health")
            self.assertEqual(status, 200)
            self.assertEqual(json.loads(data)["status"], "ok")
        finally:
            if prev_url is None:
                os.environ.pop("FILMCRAFT_PACKAGING_ANALYZER_URL", None)
            else:
                os.environ["FILMCRAFT_PACKAGING_ANALYZER_URL"] = prev_url
            mock.shutdown()
            mock.server_close()
            mock_thread.join(timeout=3)

    def test_media_search_download_url_validation_and_atomic_move(self):
        from unittest import mock as umock
        import media_downloader

        # 1. Reject local / non-HTTP / flag-like URLs
        for bad in ("file:///C:/secret.mp4", "http://127.0.0.1:8788/a.mp4", "http://192.168.1.5/v.mp4", "--exec=calc"):
            status, _, _ = self.request(
                "POST",
                "/api/v1/packaging-analyzer/media-download",
                body=json.dumps({"url": bad}).encode("utf-8"),
                headers={"Content-Type": "application/json"},
            )
            self.assertEqual(status, 400, f"expected 400 for {bad}")

        # 2. Mocked yt-dlp search returns structured candidates
        fake_search_json = json.dumps({
            "entries": [
                {
                    "id": "abc123XYZ",
                    "title": "Why Age? Kurzgesagt",
                    "channel": "Kurzgesagt",
                    "duration": 408,
                    "view_count": 5000000,
                    "url": "https://www.youtube.com/watch?v=abc123XYZ",
                }
            ]
        })
        fake_proc = subprocess.CompletedProcess(["yt-dlp"], 0, stdout=fake_search_json, stderr="")
        with umock.patch.object(media_downloader.subprocess, "run", return_value=fake_proc):
            status, _, data = self.request(
                "POST",
                "/api/v1/packaging-analyzer/media-search",
                body=json.dumps({"query": "Kurzgesagt aging", "limit": 3}).encode("utf-8"),
                headers={"Content-Type": "application/json"},
            )
            self.assertEqual(status, 200)
            body = json.loads(data)
            self.assertEqual(body["count"], 1)
            self.assertEqual(body["results"][0]["duration_tc"], "06:48")
            self.assertEqual(body["results"][0]["url"], "https://www.youtube.com/watch?v=abc123XYZ")

        # 3. Atomic move from staging dir into FilmLibrary/Films/YouTube preserves matching .srt
        lib_root = Path(self.tmp.name) / "mock_filmlib"
        stage = lib_root / "Data" / "Downloads" / "job-1"
        dest = lib_root / "Films" / "YouTube"
        stage.mkdir(parents=True, exist_ok=True)
        (stage / "Demo_[abc123].mp4").write_bytes(b"fake-mp4-video-content")
        (stage / "Demo_[abc123].zh.srt").write_text("1\n00:00:00,000 --> 00:00:02,000\n你好\n", encoding="utf-8")
        moved = media_downloader._move_downloaded_files(stage, dest)
        self.assertTrue(moved.is_file())
        self.assertEqual(moved.parent, dest)
        self.assertTrue((dest / "Demo_[abc123].zh.srt").is_file())

        # 4. Friendly Chinese error when YouTube requests login cookies
        err = media_downloader._friendly_download_error(
            ["ERROR: [youtube] xyz: Sign in to confirm you're not a bot."],
            1,
        )
        self.assertIn("Cookie", err)

    def test_in_app_youtube_cookies_save_parse_clear_and_redaction(self):
        from http.cookiejar import MozillaCookieJar
        import media_downloader

        lib_root = Path(self.tmp.name) / "cookie_filmlib"
        lib_root.mkdir(parents=True, exist_ok=True)
        prev_root = os.environ.get("FILMCRAFT_FILM_LIBRARY_ROOT")
        os.environ["FILMCRAFT_FILM_LIBRARY_ROOT"] = str(lib_root)
        try:
            # 1. Initially unconfigured
            status, _, data = self.request(
                "POST",
                "/api/v1/packaging-analyzer/media-cookies",
                body=b"{}",
                headers={"Content-Type": "application/json"},
            )
            self.assertEqual(status, 200)
            info = json.loads(data)
            self.assertFalse(info["configured"])

            # 2. Reject invalid garbage
            status, _, _ = self.request(
                "POST",
                "/api/v1/packaging-analyzer/media-cookies",
                body=json.dumps({"cookies": "not a cookie string"}).encode("utf-8"),
                headers={"Content-Type": "application/json"},
            )
            self.assertEqual(status, 400)

            # 3. Save raw browser DevTools Cookie header -> converted to valid MozillaCookieJar format
            secret_token = "SUPER_SECRET_SID_VALUE_98765"
            status, _, data = self.request(
                "POST",
                "/api/v1/packaging-analyzer/media-cookies",
                body=json.dumps({"cookies": f"Cookie: VISITOR_INFO1_LIVE=abc123; SID={secret_token}; HSID=def456"}).encode("utf-8"),
                headers={"Content-Type": "application/json"},
            )
            self.assertEqual(status, 200)
            saved_text = data.decode("utf-8")
            self.assertNotIn(secret_token, saved_text, "API response must never echo raw cookie secrets")
            saved = json.loads(saved_text)
            self.assertTrue(saved["configured"])
            self.assertEqual(saved["entry_count"], 3)
            self.assertEqual(saved["format"], "header")

            # Verify yt-dlp's MozillaCookieJar parses the saved file cleanly
            jar = MozillaCookieJar(str(lib_root / "Data" / "cookies.txt"))
            jar.load(ignore_discard=True, ignore_expires=True)
            names = {c.name for c in jar}
            self.assertEqual(names, {"VISITOR_INFO1_LIVE", "SID", "HSID"})

            # 4. Save JSON array format
            json_cookies = json.dumps([
                {"name": "SAPISID", "value": "val1", "domain": ".youtube.com", "path": "/", "secure": True},
                {"name": "PREF", "value": "tz=Asia.Shanghai", "domain": ".youtube.com", "path": "/", "secure": True},
            ])
            status, _, data = self.request(
                "POST",
                "/api/v1/packaging-analyzer/media-cookies",
                body=json.dumps({"cookies": json_cookies}).encode("utf-8"),
                headers={"Content-Type": "application/json"},
            )
            self.assertEqual(status, 200)
            saved_json = json.loads(data)
            self.assertEqual(saved_json["entry_count"], 2)
            self.assertEqual(saved_json["format"], "json")

            # 5. Clear cookies
            status, _, data = self.request(
                "POST",
                "/api/v1/packaging-analyzer/media-cookies",
                body=json.dumps({"action": "clear"}).encode("utf-8"),
                headers={"Content-Type": "application/json"},
            )
            self.assertEqual(status, 200)
            self.assertFalse(json.loads(data)["configured"])
            self.assertFalse((lib_root / "Data" / "cookies.txt").exists())
        finally:
            if prev_root is None:
                os.environ.pop("FILMCRAFT_FILM_LIBRARY_ROOT", None)
            else:
                os.environ["FILMCRAFT_FILM_LIBRARY_ROOT"] = prev_root

    def test_search_clip_assets_searches_every_selected_clip_and_deduplicates_shots(self):
        from unittest import mock as umock
        import clip_asset_search
        import source_planner

        fake_lib = {"online": True, "url": "http://127.0.0.1:8765", "film_count": 31, "films": []}
        fake_llm = {
            "clips": [
                {
                    "clip_index": 1,
                    "topic": "细胞衰老与显微镜观察",
                    "visual_direction": "实验室显微镜细胞分裂特写",
                    "library_queries": ["实验室 显微镜 细胞", "科学家 研究 特写"],
                    "external_queries": ["cell division microscope 4k"],
                },
                {
                    "clip_index": 2,
                    "topic": "城市夜景与时间流逝",
                    "visual_direction": "霓虹城市夜景车流延时镜头",
                    "library_queries": ["夜晚城市 街道 霓虹"],
                    "external_queries": ["cyberpunk city night timelapse"],
                },
            ]
        }

        def fake_shot_search(base_url: str, query: str, limit: int = 5):
            if "显微镜" in query:
                return [
                    {
                        "id": "shot-lab-1",
                        "film": "BBC 细胞",
                        "start": 10.0,
                        "end": 16.5,
                        "duration": 6.5,
                        "description": "实验室显微镜下的细胞分裂特写画面",
                        "dialogue": "",
                        "tags": ["实验室", "显微镜", "细胞"],
                        "score": 0.91,
                        "clip_url": "http://127.0.0.1:8765/media/shot-lab-1/clip.mp4",
                        "download_url": "http://127.0.0.1:8765/media/shot-lab-1/clip.mp4?download=1",
                    }
                ]
            if "科学家" in query:
                # Duplicate shot-lab-1 with lower score must deduplicate and keep 0.91
                return [
                    {"id": "shot-lab-1", "film": "BBC 细胞", "start": 10.0, "end": 16.5, "score": 0.72, "description": "dup"},
                    {"id": "shot-lab-2", "film": "科学探索", "start": 22.0, "end": 27.0, "score": 0.84, "description": "穿白大褂科学家操作仪器"},
                ]
            if "夜晚城市" in query:
                return [
                    {"id": "shot-city-1", "film": "银翼杀手", "start": 45.0, "end": 52.0, "score": 0.88, "description": "霓虹雨夜城市街道全景"}
                ]
            return []

        with (
            umock.patch.object(source_planner, "fetch_local_film_library", return_value=fake_lib),
            umock.patch.object(source_planner, "_call_openai", return_value=(fake_llm, "openai/mock")),
            umock.patch.object(clip_asset_search, "search_film_library_shots", side_effect=fake_shot_search),
        ):
            payload = {
                "title": "AI永生",
                "clips": [
                    {"clip_index": 1, "label": "clip_a.mp4", "start_ms": 5000, "end_ms": 12000, "start_tc": "00:05", "end_tc": "00:12", "text": "细胞每次分裂都会缩短端粒"},
                    {"clip_index": 2, "label": "clip_c.mp4", "start_ms": 45000, "end_ms": 54000, "start_tc": "00:45", "end_tc": "00:54", "text": "当夜幕降临整座城市依然灯火通明"},
                ],
            }
            status, _, data = self.request(
                "POST",
                "/api/v1/packaging-analyzer/search-clip-assets",
                body=json.dumps(payload, ensure_ascii=False).encode("utf-8"),
                headers={"Content-Type": "application/json"},
            )
            self.assertEqual(status, 200)
            doc = json.loads(data)
            self.assertEqual(doc["total_clips"], 2)
            self.assertEqual(doc["total_shots"], 3)
            self.assertEqual(len(doc["clips"][0]["shots"]), 2)
            self.assertEqual(doc["clips"][0]["shots"][0]["shot_id"], "shot-lab-1")
            self.assertAlmostEqual(doc["clips"][0]["shots"][0]["score"], 0.91)
            self.assertEqual(doc["clips"][1]["shots"][0]["shot_id"], "shot-city-1")

    def test_source_plan_persists_per_project_and_supports_append_and_fresh_reanalysis(self):
        from unittest import mock as umock
        import source_planner

        # Create a real server project directory so project_id persistence works end-to-end.
        status, _, proj_raw = self.request(
            "POST",
            "/api/v1/storage/projects",
            body=json.dumps({"name": "缓存测试工程"}).encode("utf-8"),
            headers={"Content-Type": "application/json"},
        )
        self.assertEqual(status, 201)
        project_id = json.loads(proj_raw)["project"]["id"]

        fake_lib = {"online": True, "url": "http://127.0.0.1:8765", "films_dir": r"Z:\FilmLibrary\Films", "film_count": 1, "films": []}
        round1 = {
            "core_themes": ["细胞衰老"],
            "editor_note": "第一轮策略",
            "youtube_videos": [{"title": "Kurzgesagt Why Age", "subtitle": "Kurzgesagt", "priority": "must", "scenes_to_clip": "细胞动画", "why": "直观"}],
            "documentaries": [{"title": "BBC《细胞》", "subtitle": "BBC · 2009", "priority": "must", "scenes_to_clip": "显微分裂", "why": "权威"}],
            "movies": [{"title": "《超体》(Lucy)", "subtitle": "2014", "priority": "must", "scenes_to_clip": "神经网络", "why": "震撼"}],
            "public_materials": [{"title": "David Sinclair TED Talk", "subtitle": "TED", "priority": "recommended", "scenes_to_clip": "演讲画面", "why": "背书"}],
            "broll_videos": [{"title": "实验室显微镜细胞延时 4K", "subtitle": "Pexels · 微距", "priority": "must", "scenes_to_clip": "延时镜头", "why": "百搭空镜"}],
        }
        round2_append = {
            "core_themes": ["AI 制药"],
            "editor_note": "追加轮次",
            "youtube_videos": [
                {"title": "Kurzgesagt Why Age", "subtitle": "dup", "priority": "must"},
                {"title": "Veritasium DNA Repair", "subtitle": "Veritasium", "priority": "recommended", "scenes_to_clip": "DNA 修复", "why": "补充原理"},
            ],
            "documentaries": [],
            "movies": [{"title": "《千钧一发》(Gattaca)", "subtitle": "1997", "priority": "recommended", "scenes_to_clip": "基因检测", "why": "经典"}],
            "public_materials": [],
            "broll_videos": [{"title": "城市深夜车流延时 4K", "subtitle": "航拍", "priority": "recommended", "scenes_to_clip": "时间流逝", "why": "转场"}],
        }

        seen_prompts = []

        def fake_llm(sys_p, user_p):
            seen_prompts.append(user_p)
            return (round1 if len(seen_prompts) == 1 else round2_append), "openai/mock"

        with (
            umock.patch.object(source_planner, "fetch_local_film_library", return_value=fake_lib),
            umock.patch.object(source_planner, "_call_llm_for_plan", side_effect=fake_llm),
        ):
            # 1. Initially no cached plan
            status, _, data = self.request(
                "POST",
                "/api/v1/packaging-analyzer/source-plan-load",
                body=json.dumps({"project_id": project_id}).encode("utf-8"),
                headers={"Content-Type": "application/json"},
            )
            self.assertEqual(status, 200)
            self.assertFalse(json.loads(data)["found"])

            # 2. First fresh analysis -> persisted in project folder
            status, _, data = self.request(
                "POST",
                "/api/v1/packaging-analyzer/source-plan",
                body=json.dumps({"title": "缓存测试工程", "project_id": project_id, "mode": "fresh", "text": "细胞衰老与人工智能医学"}).encode("utf-8"),
                headers={"Content-Type": "application/json"},
            )
            self.assertEqual(status, 200)
            p1 = json.loads(data)
            self.assertEqual(p1["analysis_rounds"], 1)
            self.assertEqual(p1["summary"]["total_recommended"], 5)
            self.assertEqual(len(p1["broll_videos"]), 1)
            self.assertTrue((self.projects_dir / project_id / "source_plan.json").is_file())

            # 3. Reopening project reloads the exact persisted plan
            status, _, data = self.request(
                "POST",
                "/api/v1/packaging-analyzer/source-plan-load",
                body=json.dumps({"project_id": project_id}).encode("utf-8"),
                headers={"Content-Type": "application/json"},
            )
            self.assertEqual(status, 200)
            loaded = json.loads(data)
            self.assertTrue(loaded["found"])
            self.assertEqual(loaded["plan"]["summary"]["total_recommended"], 5)

            # 4. Append analysis passes previous titles to exclude, merges & deduplicates, increments round
            status, _, data = self.request(
                "POST",
                "/api/v1/packaging-analyzer/source-plan",
                body=json.dumps({"title": "缓存测试工程", "project_id": project_id, "mode": "append", "text": "细胞衰老与人工智能医学"}).encode("utf-8"),
                headers={"Content-Type": "application/json"},
            )
            self.assertEqual(status, 200)
            p2 = json.loads(data)
            self.assertEqual(p2["analysis_rounds"], 2)
            self.assertIn("Kurzgesagt Why Age", seen_prompts[1])
            self.assertEqual(len(p2["youtube_videos"]), 2)
            self.assertEqual(p2["youtube_videos"][1]["round"], 2)
            self.assertEqual(len(p2["movies"]), 2)
            self.assertEqual(len(p2["broll_videos"]), 2)
            self.assertEqual(p2["summary"]["total_recommended"], 8)

    def test_source_ingest_dedups_extracts_cues_persists_and_promotes_to_library(self):
        import media_downloader
        import project_media_ingest
        import source_planner
        import time
        from unittest import mock as umock

        # Create a real project and seed a persisted source_plan.json
        status, _, data = self.request(
            "POST",
            "/api/v1/storage/projects",
            body=json.dumps({"name": "YouTube入库测试"}).encode("utf-8"),
            headers={"Content-Type": "application/json"},
        )
        self.assertEqual(status, 201)
        project_id = json.loads(data)["project"]["id"]

        films_root = Path(self.tmp.name) / "film_lib_promote"
        films_root.mkdir(parents=True, exist_ok=True)
        fake_lib = {"online": True, "url": "http://127.0.0.1:8765", "films_dir": str(films_root), "film_count": 0, "films": []}
        plan_doc = {
            "plan_id": "20261208-test",
            "project_id": project_id,
            "analysis_rounds": 1,
            "title": "YouTube入库测试",
            "youtube_videos": [{
                "category": "youtube_videos",
                "title": "AlphaFold Explained",
                "subtitle": "Kurzgesagt · 科普",
                "priority": "must",
                "covered_timecodes": ["00:05:08"],
                "scenes_to_clip": "AlphaFold protein folding 3D animation",
                "why": "核心讲解",
                "search_query": "AlphaFold protein folding",
                "in_local_library": False,
                "matched_local_film": "",
                "round": 1,
            }],
            "documentaries": [],
            "movies": [],
            "public_materials": [],
            "broll_videos": [],
            "summary": {"total_recommended": 1, "in_library_count": 0, "to_download_count": 1},
        }
        source_planner.save_project_source_plan(self.projects_dir, project_id, plan_doc)

        sample_srt = (
            "1\n00:00:12,000 --> 00:00:22,000\nWelcome to our video about biology.\n\n"
            "2\n00:01:12,000 --> 00:01:28,000\nHere AlphaFold predicts protein folding in 3D animation.\n\n"
            "3\n00:03:05,000 --> 00:03:20,000\nThanks for watching.\n"
        )
        download_calls = []

        def fake_ytdlp(job_id, url, stage_dir):
            download_calls.append(url)
            mp4 = stage_dir / "AlphaFold_Explained_[dQw4w9WgXcQ].mp4"
            mp4.write_bytes(b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom" + b"\x00" * 64)
            return mp4, sample_srt

        fake_search = {
            "query": "AlphaFold protein folding",
            "count": 1,
            "results": [{
                "id": "dQw4w9WgXcQ",
                "title": "AlphaFold Explained",
                "channel": "Kurzgesagt",
                "duration_sec": 480,
                "duration_tc": "08:00",
                "view_count": 1000000,
                "url": "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
                "source": "youtube",
            }],
            "cookies_configured": False,
        }

        with (
            umock.patch.dict(os.environ, {"FILMCRAFT_FILM_LIBRARY_DIR": str(films_root)}),
            umock.patch.object(source_planner, "fetch_local_film_library", return_value=fake_lib),
            umock.patch.object(source_planner, "_call_llm_for_plan", side_effect=RuntimeError("offline fallback")),
            umock.patch.object(media_downloader, "search_videos", return_value=fake_search),
            umock.patch.object(project_media_ingest, "_download_with_ytdlp", side_effect=fake_ytdlp),
        ):
            # 1. Search candidates: not yet downloaded
            status, _, data = self.request(
                "POST",
                "/api/v1/packaging-analyzer/source-candidates",
                body=json.dumps({"query": "AlphaFold protein folding", "limit": 3}).encode("utf-8"),
                headers={"Content-Type": "application/json"},
            )
            self.assertEqual(status, 200)
            cand_resp = json.loads(data)
            self.assertEqual(cand_resp["count"], 1)
            self.assertFalse(cand_resp["results"][0]["already_downloaded"])

            # 2. Enqueue ingest -> downloads once, extracts subtitle highlight cues, persists to source_plan.json
            status, _, data = self.request(
                "POST",
                "/api/v1/packaging-analyzer/source-ingest",
                body=json.dumps({
                    "project_id": project_id,
                    "card_key": "youtube_videos:0",
                    "url": "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
                    "title": "AlphaFold Explained",
                    "scenes_to_clip": "AlphaFold protein folding 3D animation",
                    "category": "youtube_videos",
                }).encode("utf-8"),
                headers={"Content-Type": "application/json"},
            )
            self.assertEqual(status, 202)
            job_id = json.loads(data)["job"]["job_id"]

            finished = None
            for _ in range(40):
                st, _, body = self.request(
                    "POST",
                    "/api/v1/packaging-analyzer/source-ingest-status",
                    body=json.dumps({"project_id": project_id}).encode("utf-8"),
                    headers={"Content-Type": "application/json"},
                )
                self.assertEqual(st, 200)
                jobs = json.loads(body)["jobs"]
                match = next((j for j in jobs if j["job_id"] == job_id), None)
                if match and match["status"] in {"done", "failed"}:
                    finished = match
                    break
                time.sleep(0.05)
            self.assertIsNotNone(finished)
            self.assertEqual(finished["status"], "done", finished.get("error"))
            self.assertFalse(finished["reused_cache"])
            self.assertEqual(len(download_calls), 1)
            self.assertTrue(finished["virtual_path"].startswith("/server-files/"))
            self.assertGreaterEqual(len(finished["highlight_cues"]), 1)
            self.assertEqual(finished["highlight_cues"][0]["timecode"], "01:12")

            # 3. Search candidates again -> now shows already_downloaded == True
            status, _, data = self.request(
                "POST",
                "/api/v1/packaging-analyzer/source-candidates",
                body=json.dumps({"query": "AlphaFold protein folding", "limit": 3}).encode("utf-8"),
                headers={"Content-Type": "application/json"},
            )
            self.assertEqual(status, 200)
            self.assertTrue(json.loads(data)["results"][0]["already_downloaded"])

            # 4. Second ingest for same YouTube ID -> 0s cache reuse, download_calls stays 1!
            status, _, data = self.request(
                "POST",
                "/api/v1/packaging-analyzer/source-ingest",
                body=json.dumps({
                    "project_id": project_id,
                    "card_key": "youtube_videos:0",
                    "url": "https://youtu.be/dQw4w9WgXcQ",
                    "title": "AlphaFold Explained",
                    "scenes_to_clip": "AlphaFold protein folding 3D animation",
                    "category": "youtube_videos",
                }).encode("utf-8"),
                headers={"Content-Type": "application/json"},
            )
            self.assertEqual(status, 202)
            job2_id = json.loads(data)["job"]["job_id"]
            finished2 = None
            for _ in range(40):
                _, _, body = self.request(
                    "POST",
                    "/api/v1/packaging-analyzer/source-ingest-status",
                    body=json.dumps({"project_id": project_id}).encode("utf-8"),
                    headers={"Content-Type": "application/json"},
                )
                match = next((j for j in json.loads(body)["jobs"] if j["job_id"] == job2_id), None)
                if match and match["status"] in {"done", "failed"}:
                    finished2 = match
                    break
                time.sleep(0.05)
            self.assertEqual(finished2["status"], "done")
            self.assertTrue(finished2["reused_cache"])
            self.assertEqual(len(download_calls), 1)

            # 5. Promote to local FilmLibrary -> copies MP4 + SRT atomically and marks in_local_library
            status, _, data = self.request(
                "POST",
                "/api/v1/packaging-analyzer/source-promote-library",
                body=json.dumps({
                    "project_id": project_id,
                    "card_key": "youtube_videos:0",
                    "file_id": finished["file_id"],
                    "category": "youtube_videos",
                }).encode("utf-8"),
                headers={"Content-Type": "application/json"},
            )
            self.assertEqual(status, 200)
            promoted = json.loads(data)
            self.assertTrue(promoted["ok"])
            self.assertTrue(Path(promoted["saved_path"]).is_file())
            self.assertTrue(Path(promoted["saved_path"]).with_suffix(".srt").is_file())

            # 6. Reload persisted source plan -> has imported_file_id, highlight_cues, AND in_local_library == True
            status, _, data = self.request(
                "POST",
                "/api/v1/packaging-analyzer/source-plan-load",
                body=json.dumps({"project_id": project_id}).encode("utf-8"),
                headers={"Content-Type": "application/json"},
            )
            self.assertEqual(status, 200)
            reloaded = json.loads(data)["plan"]["youtube_videos"][0]
            self.assertEqual(reloaded["imported_file_id"], finished["file_id"])
            self.assertTrue(reloaded["in_local_library"])
            self.assertEqual(reloaded["highlight_cues"][0]["timecode"], "01:12")

    def test_cookie_isolation_format_fallback_and_batch_query_ingest(self):
        import media_downloader
        import project_media_ingest
        import time
        from unittest import mock as umock

        # 1. cookies_args_isolated never passes original cookies.txt directly & EJS remote component is enabled
        base_cmd = media_downloader._ytdlp_base_cmd()
        self.assertIn("--remote-components", base_cmd)
        self.assertIn("ejs:github", base_cmd)
        ck_dir = Path(self.tmp.name) / "ck_iso_test"
        ck_dir.mkdir(parents=True, exist_ok=True)
        orig_ck = ck_dir / "cookies.txt"
        orig_ck.write_text("# Netscape HTTP Cookie File\n.youtube.com\tTRUE\t/\tTRUE\t2147483647\tSAPISID\tsecret123\n", encoding="utf-8")
        stage_dir = ck_dir / "stage"
        with umock.patch.dict(os.environ, {"FILMCRAFT_YTDLP_COOKIES_FILE": str(orig_ck)}):
            iso_args = media_downloader.cookies_args_isolated(stage_dir)
        self.assertEqual(len(iso_args), 2)
        self.assertEqual(iso_args[0], "--cookies")
        self.assertNotEqual(Path(iso_args[1]).resolve(), orig_ck.resolve())
        self.assertTrue(Path(iso_args[1]).is_file())
        # Mutating the runtime copy does not corrupt the saved cookies.txt
        Path(iso_args[1]).write_text("# overwritten by yt-dlp\n", encoding="utf-8")
        self.assertIn("SAPISID", orig_ck.read_text(encoding="utf-8"))

        # 2. _download_with_ytdlp automatically retries on Requested format is not available and succeeds
        attempts = []

        def fake_attempt(job_id, url, stg, *, fmt, sort_spec="", extra_args=None):
            attempts.append((fmt, extra_args))
            if len(attempts) == 1:
                return 1, ["ERROR: [youtube] P_fHJIYENdI: Requested format is not available. Use --list-formats for a list of available formats"]
            mp4 = stg / "Recovered_[P_fHJIYENdI].mp4"
            mp4.write_bytes(b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom" + b"\x00" * 64)
            return 0, []

        retry_stage = ck_dir / "retry_stage"
        retry_stage.mkdir(parents=True, exist_ok=True)
        with (
            umock.patch.object(project_media_ingest, "_run_ytdlp_attempt", side_effect=fake_attempt),
            umock.patch.object(project_media_ingest, "_fetch_subtitles_best_effort", side_effect=RuntimeError("HTTP Error 429: Too Many Requests")),
        ):
            video_path, srt_out = project_media_ingest._download_with_ytdlp("j_retry", "https://www.youtube.com/watch?v=P_fHJIYENdI", retry_stage)
        self.assertEqual(len(attempts), 2)
        self.assertEqual(attempts[1][0], "bv*+ba/b")
        self.assertTrue(video_path.is_file())
        self.assertEqual(srt_out, "")

        # 3. /source-ingest-batch accepts query-only items, auto-picks best candidate, and downloads all
        status, _, data = self.request(
            "POST",
            "/api/v1/storage/projects",
            body=json.dumps({"name": "批量下载测试"}).encode("utf-8"),
            headers={"Content-Type": "application/json"},
        )
        self.assertEqual(status, 201)
        project_id = json.loads(data)["project"]["id"]

        def fake_search(q, limit=3):
            vid = "batchVid001" if "One" in q else "batchVid002"
            return {
                "query": q,
                "count": 1,
                "results": [{
                    "id": vid,
                    "title": f"Video for {q}",
                    "channel": "DemoChannel",
                    "duration_sec": 180,
                    "duration_tc": "03:00",
                    "url": f"https://www.youtube.com/watch?v={vid}",
                }],
                "cookies_configured": False,
            }

        def fake_dl(job_id, url, stg):
            vid = url.split("v=")[-1]
            mp4 = stg / f"{vid}.mp4"
            mp4.write_bytes(b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom" + b"\x00" * 64)
            return mp4, ""

        with (
            umock.patch.object(media_downloader, "search_videos", side_effect=fake_search),
            umock.patch.object(project_media_ingest, "_download_with_ytdlp", side_effect=fake_dl),
        ):
            status, _, data = self.request(
                "POST",
                "/api/v1/packaging-analyzer/source-ingest-batch",
                body=json.dumps({
                    "project_id": project_id,
                    "items": [
                        {"card_key": "youtube_videos:0", "category": "youtube_videos", "query": "Topic One", "title": "Title One"},
                        {"card_key": "youtube_videos:1", "category": "youtube_videos", "query": "Topic Two", "title": "Title Two"},
                    ],
                }).encode("utf-8"),
                headers={"Content-Type": "application/json"},
            )
            self.assertEqual(status, 202)
            resp = json.loads(data)
            self.assertEqual(resp["queued_count"], 2)
            job_ids = {j["job_id"] for j in resp["jobs"]}

            done_ids = set()
            for _ in range(50):
                _, _, body = self.request(
                    "POST",
                    "/api/v1/packaging-analyzer/source-ingest-status",
                    body=json.dumps({"project_id": project_id}).encode("utf-8"),
                    headers={"Content-Type": "application/json"},
                )
                for j in json.loads(body)["jobs"]:
                    if j["job_id"] in job_ids and j["status"] == "done":
                        done_ids.add(j["job_id"])
                if done_ids == job_ids:
                    break
                time.sleep(0.05)
            self.assertEqual(done_ids, job_ids)

    def test_watch_folder_library_shot_ingest_and_direct_stdio_mcp_bridge(self):
        import agent_mcp_bridge
        import media_integrations
        import sys
        import time
        from unittest import mock as umock

        # 1. Watch folder auto-ingests newly dropped MP4 while ignoring baseline files
        watch_dir = Path(self.tmp.name) / "storyblocks_watch"
        watch_dir.mkdir(parents=True, exist_ok=True)
        (watch_dir / "old_before_start.mp4").write_bytes(b"\x00\x00\x00\x18ftypmp42" + b"\x00" * 5000)

        st, _, data = self.request(
            "POST",
            "/api/v1/packaging-analyzer/watch-folder",
            body=json.dumps({"action": "start", "project_id": "proj_watch", "folder": str(watch_dir)}).encode("utf-8"),
            headers={"Content-Type": "application/json"},
        )
        self.assertEqual(st, 200)
        self.assertTrue(json.loads(data)["enabled"])

        try:
            # Drop a brand-new simulated Storyblocks 4K MP4
            (watch_dir / "storyblocks_cell_4k.mp4").write_bytes(b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom" + b"\x00" * 8192)
            # Trigger two quick scans directly so test doesn't wait multiple seconds
            media_integrations._scan_watch_once(self.server.storage)
            media_integrations._scan_watch_once(self.server.storage)

            st, _, data = self.request(
                "POST",
                "/api/v1/packaging-analyzer/watch-folder",
                body=json.dumps({"action": "status", "project_id": "proj_watch"}).encode("utf-8"),
                headers={"Content-Type": "application/json"},
            )
            self.assertEqual(st, 200)
            wstatus = json.loads(data)
            self.assertEqual(wstatus["ingested_count"], 1)
            self.assertEqual(wstatus["items"][0]["name"], "storyblocks_cell_4k.mp4")
            self.assertTrue(wstatus["items"][0]["virtual_path"].startswith("/server-files/"))
        finally:
            self.request(
                "POST",
                "/api/v1/packaging-analyzer/watch-folder",
                body=json.dumps({"action": "stop"}).encode("utf-8"),
                headers={"Content-Type": "application/json"},
            )

        # 2. Local Z:\FilmLibrary shot search & 0.5s server-local ingest + cache reuse
        fake_mp4 = b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom" + b"\x00" * 2048

        class _FakeResp:
            def __init__(self, payload: bytes):
                self._buf = io.BytesIO(payload)

            def read(self, n=-1):
                return self._buf.read(n)

            def __enter__(self):
                return self

            def __exit__(self, *a):
                return False

        class _FakeOpener:
            def __init__(self):
                self.urls = []

            def open(self, url, timeout=10):
                self.urls.append(str(url))
                if "/api/search" in str(url):
                    return _FakeResp(
                        json.dumps({
                            "shots": [{
                                "id": "shot_abc123",
                                "film": "Interstellar.2014",
                                "start": 120.0,
                                "end": 126.5,
                                "duration": 6.5,
                                "description": "航天员凝视黑洞吸积盘",
                                "score": 0.89,
                            }]
                        }).encode("utf-8")
                    )
                return _FakeResp(fake_mp4)

        fake_opener = _FakeOpener()
        with umock.patch.object(media_integrations, "_direct_local_opener", return_value=fake_opener):
            st, _, data = self.request(
                "POST",
                "/api/v1/packaging-analyzer/library-shots-search",
                body=json.dumps({"query": "黑洞", "film": "Interstellar", "limit": 5}).encode("utf-8"),
                headers={"Content-Type": "application/json"},
            )
            self.assertEqual(st, 200)
            sresp = json.loads(data)
            self.assertEqual(sresp["count"], 1)
            self.assertEqual(sresp["shots"][0]["shot_id"], "shot_abc123")

            st, _, data = self.request(
                "POST",
                "/api/v1/packaging-analyzer/library-shot-ingest",
                body=json.dumps({"shot_id": "shot_abc123", "film": "Interstellar", "timecode": "02:00"}).encode("utf-8"),
                headers={"Content-Type": "application/json"},
            )
            self.assertEqual(st, 200)
            ing = json.loads(data)
            self.assertFalse(ing["reused_cache"])
            self.assertTrue(ing["virtual_path"].startswith("/server-files/"))

            # Second call hits fl:shot_abc123 cache directly
            st, _, data = self.request(
                "POST",
                "/api/v1/packaging-analyzer/library-shot-ingest",
                body=json.dumps({"shot_id": "shot_abc123", "film": "Interstellar", "timecode": "02:00"}).encode("utf-8"),
                headers={"Content-Type": "application/json"},
            )
            self.assertEqual(st, 200)
            self.assertTrue(json.loads(data)["reused_cache"])

        # 3. Direct stdio MCP Client reads config.toml without leaking secrets and invokes tools/list + tools/call
        mock_mcp_script = Path(self.tmp.name) / "mock_mcp.py"
        mock_mcp_script.write_text(
            "import json, sys\n"
            "for line in sys.stdin:\n"
            "    msg = json.loads(line)\n"
            "    m = msg.get('method')\n"
            "    if m == 'initialize':\n"
            "        print(json.dumps({'jsonrpc':'2.0','id':msg['id'],'result':{'protocolVersion':'2024-11-05','capabilities':{}}}), flush=True)\n"
            "    elif m == 'tools/list':\n"
            "        print(json.dumps({'jsonrpc':'2.0','id':msg['id'],'result':{'tools':[{'name':'echo_query','description':'Echo test','inputSchema':{'properties':{'query':{'type':'string'}},'required':['query']}}]}}), flush=True)\n"
            "    elif m == 'tools/call':\n"
            "        q = msg['params']['arguments'].get('query','')\n"
            "        print(json.dumps({'jsonrpc':'2.0','id':msg['id'],'result':{'content':[{'type':'text','text':'HIT:' + q}]}}), flush=True)\n",
            encoding="utf-8",
        )
        cfg_file = Path(self.tmp.name) / "codex_config.toml"
        exe_esc = sys.executable.replace("\\", "\\\\")
        script_esc = str(mock_mcp_script).replace("\\", "\\\\")
        cfg_file.write_text(
            f'[mcp_servers.demo_search]\ncommand = "{exe_esc}"\nargs = ["{script_esc}"]\n\n[mcp_servers.demo_search.env]\nSECRET_KEY = "super-secret-value"\n',
            encoding="utf-8",
        )
        with umock.patch.dict(os.environ, {"FILMCRAFT_MCP_CONFIG_PATH": str(cfg_file)}):
            st, _, data = self.request("POST", "/api/v1/packaging-analyzer/mcp-servers", body=b"{}", headers={"Content-Type": "application/json"})
            self.assertEqual(st, 200)
            self.assertNotIn(b"super-secret-value", data)
            self.assertEqual(json.loads(data)["servers"][0]["name"], "demo_search")

            st, _, data = self.request(
                "POST",
                "/api/v1/packaging-analyzer/mcp-tools",
                body=json.dumps({"server": "demo_search"}).encode("utf-8"),
                headers={"Content-Type": "application/json"},
            )
            self.assertEqual(st, 200)
            self.assertEqual(json.loads(data)["tools"][0]["name"], "echo_query")

            st, _, data = self.request(
                "POST",
                "/api/v1/packaging-analyzer/mcp-call",
                body=json.dumps({"server": "demo_search", "tool": "echo_query", "arguments": {"query": "AlphaFold"}}).encode("utf-8"),
                headers={"Content-Type": "application/json"},
            )
            self.assertEqual(st, 200)
            self.assertEqual(json.loads(data)["text"], "HIT:AlphaFold")

    def test_openlist_bridge_magnet_search_offline_push_redaction_and_pull(self):
        from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
        from unittest import mock as umock
        import agent_mcp_bridge
        import media_downloader
        import openlist_bridge

        fake_mp4 = b"\x00\x00\x00\x18ftypmp42" + (b"\x00" * 4096)
        offline_calls: list[dict] = []
        signed_ua: list[str] = []

        class _FakeOpenList(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def _send(self, obj, code=200):
                raw = json.dumps(obj).encode("utf-8")
                self.send_response(code)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def do_GET(self):
                if self.path == "/api/public/settings":
                    return self._send({"code": 200, "data": {"version": "v4.2.10", "site_title": "OpenList"}})
                if self.path == "/api/public/offline_download_tools":
                    return self._send({"code": 200, "data": ["115 Cloud", "SimpleHttp"]})
                if self.path.startswith("/api/admin/task/offline_download/"):
                    return self._send({"code": 200, "data": []})
                if self.path.startswith("/d/"):
                    if signed_ua and self.headers.get("User-Agent") != signed_ua[-1]:
                        self.send_response(403)
                        self.end_headers()
                        return
                    self.send_response(200)
                    self.send_header("Content-Type", "video/mp4")
                    self.send_header("Content-Length", str(len(fake_mp4)))
                    self.end_headers()
                    self.wfile.write(fake_mp4)
                    return
                self._send({"code": 404, "message": "not found"}, 404)

            def do_POST(self):
                n = int(self.headers.get("Content-Length") or "0")
                body = json.loads(self.rfile.read(n).decode("utf-8")) if n else {}
                if self.path == "/api/auth/login":
                    if body.get("username") == "admin" and body.get("password") == "ol-secret-pw":
                        return self._send({"code": 200, "data": {"token": "jwt-secret-tok"}})
                    return self._send({"code": 400, "message": "bad creds"})
                if self.headers.get("Authorization") != "jwt-secret-tok":
                    return self._send({"code": 401, "message": "unauthorized"})
                if self.path == "/api/fs/list":
                    if body.get("path") == "/":
                        return self._send({"code": 200, "data": {"content": [{"name": "115", "is_dir": True, "size": 0}]}})
                    return self._send({"code": 200, "data": {"content": [{"name": "Interstellar.2014.1080p.mp4", "is_dir": False, "size": len(fake_mp4)}]}})
                if self.path == "/api/fs/add_offline_download":
                    offline_calls.append(body)
                    return self._send({"code": 200, "data": {"tasks": [{"id": "tk1", "name": "Interstellar"}]}})
                if self.path == "/api/fs/get":
                    signed_ua.append(self.headers.get("User-Agent") or "")
                    return self._send({"code": 200, "data": {"name": "Interstellar.2014.1080p.mp4", "size": len(fake_mp4), "raw_url": f"http://127.0.0.1:{ol_port}/d/115/Interstellar.2014.1080p.mp4"}})
                self._send({"code": 200, "data": {}})

        ol_srv = ThreadingHTTPServer(("127.0.0.1", 0), _FakeOpenList)
        ol_port = ol_srv.server_address[1]
        ol_thread = threading.Thread(target=ol_srv.serve_forever, daemon=True)
        ol_thread.start()
        fake_films_dir = Path(self.tmp.name) / "FakeFilmLibraryFilms"
        try:
            def _fake_mcp(srv, tool, args):
                if tool == "search_torrents":
                    return {
                        "ok": True,
                        "text": "{'id': 'tid-1', 'filename': 'Interstellar.2014.1080p.x264.mp4', 'size': '2.3 GB', 'seeders': 900, 'leechers': 20, 'source': '1337x.to', 'date': '2024-01-01'}\n"
                                "{'id': 'tid-2', 'filename': 'Interstellar.2014.720p.mp4', 'size': '900 MB', 'seeders': 100, 'leechers': 5, 'source': 'yts', 'date': '2024-01-01'}",
                    }
                if tool == "get_torrent":
                    return {"ok": True, "text": "<untrusted>\nmagnet:?xt=urn:btih:0123456789ABCDEF0123456789ABCDEF01234567&dn=Interstellar\n</untrusted>"}
                raise AssertionError(f"unexpected tool {tool}")

            with umock.patch.object(agent_mcp_bridge, "call_mcp_tool", side_effect=_fake_mcp), umock.patch.object(
                media_downloader, "films_dir", return_value=fake_films_dir
            ):
                # 1. Structured magnet search prefers 1080p over 720p
                st, _, data = self.request(
                    "POST",
                    "/api/v1/packaging-analyzer/torrent-search",
                    body=json.dumps({"query": "Interstellar 2014"}).encode("utf-8"),
                    headers={"Content-Type": "application/json"},
                )
                self.assertEqual(st, 200)
                sr = json.loads(data)
                self.assertEqual(sr["count"], 2)
                self.assertEqual(sr["results"][0]["id"], "tid-1")

                # 2. Save OpenList config -> authenticates, discovers /115 mount, NEVER echoes password/token
                st, _, data = self.request(
                    "POST",
                    "/api/v1/packaging-analyzer/openlist-config",
                    body=json.dumps({"url": f"http://127.0.0.1:{ol_port}", "username": "admin", "password": "ol-secret-pw"}).encode("utf-8"),
                    headers={"Content-Type": "application/json"},
                )
                self.assertEqual(st, 200)
                self.assertNotIn(b"ol-secret-pw", data)
                self.assertNotIn(b"jwt-secret-tok", data)
                ol_st = json.loads(data)
                self.assertTrue(ol_st["authenticated"])
                self.assertEqual(ol_st["mounts"], ["/115"])
                self.assertEqual(ol_st["recommended_tool"], "115 Cloud")

                # 3. 1-click push torrent_id -> resolves magnet & calls OpenList /api/fs/add_offline_download
                st, _, data = self.request(
                    "POST",
                    "/api/v1/packaging-analyzer/openlist-offline",
                    body=json.dumps({"torrent_id": "tid-1"}).encode("utf-8"),
                    headers={"Content-Type": "application/json"},
                )
                self.assertEqual(st, 200)
                self.assertEqual(len(offline_calls), 1)
                self.assertEqual(offline_calls[0]["tool"], "115 Cloud")
                self.assertEqual(offline_calls[0]["path"], "/115")
                self.assertTrue(offline_calls[0]["urls"][0].startswith("magnet:?xt=urn:btih:"))

                # 4. List completed video in /115 and pull atomically to Z:\FilmLibrary\Films
                st, _, data = self.request(
                    "POST",
                    "/api/v1/packaging-analyzer/openlist-list",
                    body=json.dumps({"path": "/115"}).encode("utf-8"),
                    headers={"Content-Type": "application/json"},
                )
                self.assertEqual(st, 200)
                entries = json.loads(data)["entries"]
                self.assertEqual(entries[0]["name"], "Interstellar.2014.1080p.mp4")

                st, _, data = self.request(
                    "POST",
                    "/api/v1/packaging-analyzer/openlist-pull",
                    body=json.dumps({"path": "/115/Interstellar.2014.1080p.mp4", "destination": "library"}).encode("utf-8"),
                    headers={"Content-Type": "application/json"},
                )
                self.assertEqual(st, 202)
                jid = json.loads(data)["job"]["job_id"]
                deadline = time.monotonic() + 10.0
                done_job = None
                while time.monotonic() < deadline:
                    _, _, sdata = self.request("POST", "/api/v1/packaging-analyzer/openlist-status", body=b"{}", headers={"Content-Type": "application/json"})
                    jobs = json.loads(sdata)["pull_jobs"]
                    match = next((j for j in jobs if j["job_id"] == jid and j["status"] == "done"), None)
                    if match:
                        done_job = match
                        break
                    time.sleep(0.1)
                self.assertIsNotNone(done_job)
                self.assertTrue((fake_films_dir / "Interstellar.2014.1080p.mp4").is_file())

                # 5. 1-click openlist-auto-ingest (search -> isolated /115/FilmCraft/<job> -> subfolder scan -> Storage ingest + cache dedup)
                st, _, data = self.request(
                    "POST",
                    "/api/v1/packaging-analyzer/openlist-auto-ingest",
                    body=json.dumps({"project_id": "", "card_key": "movies:0", "category": "movies", "query": "Interstellar 2014", "title": "Interstellar"}).encode("utf-8"),
                    headers={"Content-Type": "application/json"},
                )
                self.assertEqual(st, 202)
                auto_jid = json.loads(data)["job"]["job_id"]
                deadline = time.monotonic() + 12.0
                auto_done = None
                while time.monotonic() < deadline:
                    _, _, sdata = self.request("POST", "/api/v1/packaging-analyzer/source-ingest-status", body=b"{}", headers={"Content-Type": "application/json"})
                    jobs = json.loads(sdata)["jobs"]
                    m = next((j for j in jobs if j["job_id"] == auto_jid and j["status"] in {"done", "failed"}), None)
                    if m:
                        auto_done = m
                        break
                    time.sleep(0.15)
                self.assertIsNotNone(auto_done)
                self.assertEqual(auto_done["status"], "done", auto_done.get("error"))
                self.assertTrue(auto_done["virtual_path"].startswith("/server-files/"))

                # 6. Documentary query noise stripping + 0-torrent -> automatic YouTube fallback
                variants = openlist_bridge._torrent_query_variants("The Age of AI PBS NOVA", "The Age of AI: And Our Human Future")
                self.assertIn("The Age of AI", variants)

                import project_media_ingest
                yt_fallback_calls: list[str] = []

                def _fake_yt_run(st_arg, jid_arg):
                    yt_fallback_calls.append(jid_arg)
                    project_media_ingest._update_job(jid_arg, status="done", stage_label="YT fallback ok", percent=100.0, virtual_path="/server-files/yt-fb/doc.mp4")

                with umock.patch.object(agent_mcp_bridge, "call_mcp_tool", return_value={"ok": True, "text": ""}), umock.patch.object(
                    project_media_ingest,
                    "search_candidates",
                    return_value={"results": [{"id": "ytDoc1", "title": "The Age of AI Full Documentary", "url": "https://www.youtube.com/watch?v=ytDoc1", "duration_sec": 2400}]},
                ), umock.patch.object(project_media_ingest, "_run_project_ingest_job", side_effect=_fake_yt_run):
                    st, _, data = self.request(
                        "POST",
                        "/api/v1/packaging-analyzer/openlist-auto-ingest",
                        body=json.dumps({"project_id": "", "card_key": "documentaries:0", "category": "documentaries", "query": "The Age of AI PBS NOVA", "title": "The Age of AI"}).encode("utf-8"),
                        headers={"Content-Type": "application/json"},
                    )
                    self.assertEqual(st, 202)
                    fb_jid = json.loads(data)["job"]["job_id"]
                    deadline = time.monotonic() + 8.0
                    while time.monotonic() < deadline and fb_jid not in yt_fallback_calls:
                        time.sleep(0.1)
                    self.assertIn(fb_jid, yt_fallback_calls)

                # 7. Per-category focus_category append only appends to the requested category
                import source_planner
                st_c, _, cdata = self.request("POST", "/api/v1/storage/projects", body=json.dumps({"name": "FocusAppendTest"}).encode("utf-8"), headers={"Content-Type": "application/json"})
                self.assertEqual(st_c, 201)
                cdata_obj = json.loads(cdata)
                pid = (cdata_obj.get("project") or cdata_obj)["id"]
                with umock.patch.object(
                    source_planner,
                    "_call_llm_for_plan",
                    side_effect=[
                        ({"core_themes": ["AI"], "movies": [{"title": "Her"}], "documentaries": [{"title": "Human Nature"}]}, "mock"),
                        ({"core_themes": ["AI"], "movies": [{"title": "ShouldBeIgnored"}], "documentaries": [{"title": "Human Nature"}, {"title": "AlphaGo"}]}, "mock"),
                    ],
                ):
                    p1 = source_planner.generate_source_plan("Test", "00:00:01 AI", project_id=pid, projects_dir=self.server.storage.projects_root, mode="fresh")
                    self.assertEqual(len(p1["documentaries"]), 1)
                    self.assertEqual(len(p1["movies"]), 1)
                    p2 = source_planner.generate_source_plan("Test", "00:00:01 AI", project_id=pid, projects_dir=self.server.storage.projects_root, mode="append", focus_category="documentaries")
                    self.assertEqual([d["title"] for d in p2["documentaries"]], ["Human Nature", "AlphaGo"])
                    self.assertEqual([m["title"] for m in p2["movies"]], ["Her"])
        finally:
            ol_srv.shutdown()
            ol_srv.server_close()

    def test_source_locate_clips_from_subtitle_and_scene_fallback(self) -> None:
        import clip_locator
        import source_planner
        from unittest import mock as umock

        st_c, _, cdata = self.request(
            "POST",
            "/api/v1/storage/projects",
            body=json.dumps({"name": "LocateClipsTest"}).encode("utf-8"),
            headers={"Content-Type": "application/json"},
        )
        self.assertEqual(st_c, 201)
        pid = (json.loads(cdata).get("project") or json.loads(cdata))["id"]
        source_planner.save_project_source_plan(
            self.server.storage.projects_root,
            pid,
            {"movies": [{"title": "Her (2013)", "scenes_to_clip": "AI emotional voice conversation"}]},
        )

        # Ingest a fake MP4 file into Storage
        tmp_mp4 = Path(self.tmp.name) / "Her.2013.mp4"
        tmp_mp4.write_bytes(b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom" + b"\x00" * 512)
        rec = self.server.storage.ingest_local_file(tmp_mp4, "Her.2013.mp4")
        fid = rec["id"]

        # 1. Raw video with no subtitles -> scene_sample fallback + persistence to source_plan.json
        with umock.patch.object(clip_locator, "_cues_from_film_library", return_value=[]), umock.patch.object(
            clip_locator, "_probe_video_metadata", return_value=(7200.0, [])
        ):
            st, _, data = self.request(
                "POST",
                "/api/v1/packaging-analyzer/source-locate-clips",
                body=json.dumps({"project_id": pid, "card_key": "movies:0", "file_id": fid, "title": "Her", "scenes_to_clip": "AI emotional voice", "max_cues": 4}).encode("utf-8"),
                headers={"Content-Type": "application/json"},
            )
            self.assertEqual(st, 200)
            res = json.loads(data)
            self.assertEqual(res["source"], "scene_sample")
            self.assertEqual(len(res["highlight_cues"]), 4)
            self.assertGreater(res["highlight_cues"][0]["start_sec"], 100.0)
            saved = source_planner.load_project_source_plan(self.server.storage.projects_root, pid)
            self.assertEqual(len(saved["movies"][0]["highlight_cues"]), 4)

        # 2. Sidecar SRT next to video -> subtitle tier wins
        video_path, _, _ = self.server.storage.resolve_file(fid)
        (video_path.parent / "Her.2013.en.srt").write_text(
            "1\n00:12:05,000 --> 00:12:12,000\nI feel like this AI voice understands human emotion deeply.\n\n"
            "2\n00:35:20,000 --> 00:35:28,000\nWalking through the future city talking to Samantha.\n",
            encoding="utf-8",
        )
        with umock.patch.object(clip_locator, "_cues_from_film_library", return_value=[]), umock.patch.object(
            clip_locator, "_probe_video_metadata", return_value=(7200.0, [])
        ):
            st, _, data = self.request(
                "POST",
                "/api/v1/packaging-analyzer/source-locate-clips",
                body=json.dumps({"project_id": pid, "card_key": "movies:0", "file_id": fid, "title": "Her", "scenes_to_clip": "AI voice emotion"}).encode("utf-8"),
                headers={"Content-Type": "application/json"},
            )
            self.assertEqual(st, 200)
            res = json.loads(data)
            self.assertEqual(res["source"], "subtitle")
            self.assertGreaterEqual(len(res["highlight_cues"]), 1)
            self.assertAlmostEqual(res["highlight_cues"][0]["start_sec"], 725.0, delta=5.0)

    def test_rough_cut_plan_and_sfx_generate(self) -> None:
        import proxies as proxies_mod

        ffmpeg = proxies_mod.find_ffmpeg()
        if not ffmpeg:
            self.skipTest("ffmpeg required for rough-cut and SFX synthesis test")

        # 1. Generate a 5s WAV with a 2.0s silence gap in the middle (1.0s tone, 2.0s silence, 2.0s tone)
        wav_path = Path(self.tmp.name) / "speech_with_pause.wav"
        subprocess.run(
            [
                ffmpeg,
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=1.0",
                "-f",
                "lavfi",
                "-i",
                "anullsrc=r=48000:cl=stereo:d=2.0",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=520:duration=2.0",
                "-filter_complex",
                "[0:a][1:a][2:a]concat=n=3:v=0:a=1[out]",
                "-map",
                "[out]",
                str(wav_path),
            ],
            check=True,
        )
        rec = self.server.storage.ingest_local_file(wav_path, "speech_with_pause.wav")
        srt_sample = "1\n00:00:04,200 --> 00:00:04,800\n嗯\n"
        st, _, data = self.request(
            "POST",
            "/api/v1/packaging-analyzer/rough-cut-plan",
            body=json.dumps(
                {
                    "segments": [{"file_id": rec["id"], "source_in_sec": 0.0, "duration_sec": 5.0, "timeline_start_sec": 10.0}],
                    "srt": srt_sample,
                    "min_silence_sec": 0.75,
                    "pad_sec": 0.12,
                }
            ).encode("utf-8"),
            headers={"Content-Type": "application/json"},
        )
        self.assertEqual(st, 200)
        rc = json.loads(data)
        self.assertTrue(rc["ok"])
        self.assertGreaterEqual(rc["silence_count"], 1)
        self.assertGreaterEqual(rc["filler_count"], 1)
        silence_reg = next(r for r in rc["cut_regions"] if r["kind"] == "silence")
        self.assertGreaterEqual(silence_reg["start_sec"], 10.9)
        self.assertLessEqual(silence_reg["end_sec"], 13.1)

        # 2. Synthesize whoosh SFX WAV into Storage and verify second call hits cache
        st1, _, d1 = self.request(
            "POST",
            "/api/v1/packaging-analyzer/sfx-generate",
            body=json.dumps({"preset": "whoosh"}).encode("utf-8"),
            headers={"Content-Type": "application/json"},
        )
        self.assertEqual(st1, 200)
        s1 = json.loads(d1)
        self.assertTrue(s1["ok"])
        self.assertFalse(s1["cached"])
        self.assertTrue(s1["virtual_path"].startswith("/server-files/"))
        self.assertGreater(s1["bytes"], 1000)

        st2, _, d2 = self.request(
            "POST",
            "/api/v1/packaging-analyzer/sfx-generate",
            body=json.dumps({"preset": "whoosh"}).encode("utf-8"),
            headers={"Content-Type": "application/json"},
        )
        self.assertEqual(st2, 200)
        s2 = json.loads(d2)
        self.assertTrue(s2["cached"])
        self.assertEqual(s1["file_id"], s2["file_id"])

    def test_storage_overview_and_safe_orphan_cleanup(self) -> None:
        # 1. Create a project and two files: one referenced by the project, one unreferenced orphan
        st_p, _, pdata = self.request(
            "POST",
            "/api/v1/storage/projects",
            body=json.dumps({"name": "StorageGovTest"}).encode("utf-8"),
            headers={"Content-Type": "application/json"},
        )
        self.assertEqual(st_p, 201)
        pid = (json.loads(pdata).get("project") or json.loads(pdata))["id"]

        used_src = Path(self.tmp.name) / "used_clip.bin"
        used_src.write_bytes(b"USED" * 1024)
        used_rec = self.server.storage.ingest_local_file(used_src, "used_clip.bin")

        orphan_src = Path(self.tmp.name) / "orphan_clip.bin"
        orphan_src.write_bytes(b"ORPH" * 2048)
        orphan_rec = self.server.storage.ingest_local_file(orphan_src, "orphan_clip.bin")

        # Save minimal valid .fcproj referencing only used_rec["path"]
        fcproj = json.dumps({"version": 1, "name": "StorageGovTest", "items": {"1": {"path": used_rec["path"]}}}).encode("utf-8")
        st_s, _, _ = self.request("PUT", f"/api/v1/storage/projects/{pid}", body=fcproj, headers={"Content-Type": "application/json"})
        self.assertEqual(st_s, 200)

        # 2. Check storage-overview accurately marks referenced vs orphan
        st_ov, _, ov_data = self.request("POST", "/api/v1/packaging-analyzer/storage-overview", body=b"{}", headers={"Content-Type": "application/json"})
        self.assertEqual(st_ov, 200)
        ov = json.loads(ov_data)
        by_id = {f["id"]: f for f in ov["files"]}
        self.assertTrue(by_id[used_rec["id"]]["referenced"])
        self.assertFalse(by_id[orphan_rec["id"]]["referenced"])
        self.assertGreaterEqual(ov["orphan_file_count"], 1)

        # 3. Run storage-cleanup -> orphan removed, referenced file completely untouched!
        st_cl, _, cl_data = self.request("POST", "/api/v1/packaging-analyzer/storage-cleanup", body=b"{}", headers={"Content-Type": "application/json"})
        self.assertEqual(st_cl, 200)
        cl = json.loads(cl_data)
        self.assertGreaterEqual(cl["removed_files"], 1)
        self.assertGreater(cl["freed_bytes"], 8000)
        # Referenced file still resolves cleanly; orphan is gone (404)
        self.server.storage.resolve_file(used_rec["id"])
        with self.assertRaises(Exception):
            self.server.storage.resolve_file(orphan_rec["id"])

    def test_stack_health_endpoint_reports_all_four_services(self) -> None:
        st, _, data = self.request("GET", "/api/v1/stack/health")
        self.assertEqual(st, 200)
        payload = json.loads(data)
        self.assertTrue(payload["ok"])
        services = payload["services"]
        for key in ("filmcraft", "packaging_analyzer", "film_library", "openlist"):
            self.assertIn(key, services)
        self.assertTrue(services["filmcraft"]["online"])

    def test_openlist_115_errcode_10008_parsing_and_duplicate_skip_fallback(self) -> None:
        import openlist_bridge
        import project_media_ingest
        from unittest import mock as umock

        # 1. Long base64 `"data"` precedes `"errcode": 10008` -> must extract clean Chinese message without base64 leak
        raw_10008 = 'failed to add offline download task: {"data":"' + ("A" * 1800) + '","errcode":10008,"error_msg":"任务已存在，请勿输入重复的链接地址","state":false}: unexpected error'
        code, msg = openlist_bridge._parse_openlist_error(raw_10008)
        self.assertEqual(code, 10008)
        self.assertIn("任务已存在", msg)
        self.assertNotIn("AAAA", msg)

        code99, msg99 = openlist_bridge._parse_openlist_error('{"state":false,"error_msg":"请重新登录","errno":99}')
        self.assertEqual(code99, 99)
        self.assertIn("重新扫码", msg99)

        # 2. When magnet #1 is already stuck in OpenList undone queue and no fresh magnets remain -> cascades to YouTube
        stuck_hash = "cf24624d4ee4639229189acc94ca7de0a9ed756e"
        yt_called: list[str] = []

        def _fake_yt_run(st_arg, jid_arg):
            yt_called.append(jid_arg)
            project_media_ingest._update_job(jid_arg, status="done", stage_label="YT fallback ok", percent=100.0, virtual_path="/server-files/yt-fb/imm.mp4")

        with umock.patch.object(
            openlist_bridge, "search_torrents_structured", return_value={"results": [{"id": "t1", "filename": "The.Immortalists.2014.1080p.mkv"}]}
        ), umock.patch.object(
            openlist_bridge, "resolve_magnet_from_torrent_id", return_value=f"magnet:?xt=urn:btih:{stuck_hash}&dn=The+Immortalists"
        ), umock.patch.object(
            openlist_bridge, "_ensure_token", return_value="tok"
        ), umock.patch.object(
            openlist_bridge, "_active_openlist_offline_hashes", return_value={stuck_hash}
        ), umock.patch.object(
            project_media_ingest,
            "search_candidates",
            return_value={"results": [{"id": "ytImm1", "title": "The Immortalists Full Documentary", "url": "https://www.youtube.com/watch?v=ytImm1", "duration_sec": 4500}]},
        ), umock.patch.object(project_media_ingest, "_run_project_ingest_job", side_effect=_fake_yt_run):
            st, _, data = self.request(
                "POST",
                "/api/v1/packaging-analyzer/openlist-auto-ingest",
                body=json.dumps({"project_id": "", "card_key": "documentaries:3", "category": "documentaries", "query": "The Immortalists", "title": "The Immortalists"}).encode("utf-8"),
                headers={"Content-Type": "application/json"},
            )
            self.assertEqual(st, 202)
            jid = json.loads(data)["job"]["job_id"]
            deadline = time.monotonic() + 8.0
            while time.monotonic() < deadline and jid not in yt_called:
                time.sleep(0.1)
            self.assertIn(jid, yt_called)

    def test_torrent_title_relevance_filter_and_mkv_remux_to_mp4(self) -> None:
        import openlist_bridge
        import proxies as proxies_mod

        # 1. Relevance filter rejects unrelated anime/TV spam while accepting real movies/documentaries
        self.assertFalse(
            openlist_bridge._torrent_matches_title(
                "The.Laid-Off.Cheat-Granting.Mage.Enjoys.a.Second.Lease.on.Life.S01E10.1080p.mkv",
                "The Age of AI",
                "The Age of AI: And Our Human Future",
            )
        )
        self.assertFalse(
            openlist_bridge._torrent_matches_title(
                "visionquest.s01e08.1080p.web.h264-cakes.mkv",
                "Carrie 2026 S01E08",
                "Carrie",
            )
        )
        self.assertTrue(
            openlist_bridge._torrent_matches_title(
                "Ghost in the Shell 1995 BluRay 1080p DDP 5 1 x264-hallowed.mkv",
                "Ghost in the Shell 1995",
                "攻壳机动队 Ghost in the Shell",
            )
        )
        self.assertTrue(
            openlist_bridge._torrent_matches_title(
                "Human Nature 2001 1080p BluRay x264-OFT.mkv",
                "Human Nature",
                "Human Nature",
            )
        )

        # 2. _ensure_web_mp4 remuxes a real MKV (H.264 + AC3) into a faststart MP4 with AAC audio
        ffmpeg = proxies_mod.find_ffmpeg()
        if not ffmpeg:
            self.skipTest("ffmpeg required for MKV -> MP4 remux test")
        stage = Path(self.tmp.name) / "mkv_stage"
        stage.mkdir(parents=True, exist_ok=True)
        src_mkv = stage / "sample_doc.mkv"
        subprocess.run(
            [
                ffmpeg,
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=320x180:d=1.0",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=1.0",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "ac3",
                str(src_mkv),
            ],
            check=True,
        )
        out_path, out_name = openlist_bridge._ensure_web_mp4(src_mkv, stage)
        self.assertEqual(out_name, "sample_doc.mp4")
        self.assertTrue(out_path.is_file())
        self.assertFalse(src_mkv.exists())
        header = out_path.read_bytes()[:12]
        self.assertEqual(header[4:8], b"ftyp")

    def test_auto_broll_io_blends_project_assets_and_film_library_without_overlap(self) -> None:
        import auto_broll
        import clip_asset_search
        import media_integrations
        import source_planner
        from unittest import mock as umock

        # 1. Create a project with an imported movie in source_plan.json covering 00:00:05
        st_p, _, pdata = self.request(
            "POST",
            "/api/v1/storage/projects",
            body=json.dumps({"name": "AutoBrollTest"}).encode("utf-8"),
            headers={"Content-Type": "application/json"},
        )
        self.assertEqual(st_p, 201)
        pid = (json.loads(pdata).get("project") or json.loads(pdata))["id"]

        her_mp4 = Path(self.tmp.name) / "Her.2013.mp4"
        her_mp4.write_bytes(b"\x00\x00\x00\x18ftypmp42" + b"H" * 2048)
        her_rec = self.server.storage.ingest_local_file(her_mp4, "Her.2013.mp4")

        shot_mp4 = Path(self.tmp.name) / "FL_City_01.mp4"
        shot_mp4.write_bytes(b"\x00\x00\x00\x18ftypmp42" + b"C" * 2048)
        shot_rec = self.server.storage.ingest_local_file(shot_mp4, "FL_City_01.mp4")

        source_planner.save_project_source_plan(
            self.server.storage.projects_root,
            pid,
            {
                "movies": [
                    {
                        "title": "她 Her",
                        "scenes_to_clip": "AI 与人类情感对话 未来都市",
                        "covered_timecodes": ["00:00:05"],
                        "imported_file_id": her_rec["id"],
                        "imported_name": her_rec["name"],
                        "imported_virtual_path": her_rec["path"],
                        "imported_file_url": her_rec["url"],
                        "imported_bytes": her_rec["bytes"],
                        "highlight_cues": [
                            {"start_sec": 120.0, "end_sec": 126.0, "timecode": "02:00", "label": "AI 情感对话"},
                        ],
                    }
                ]
            },
        )

        srt = (
            "1\n00:00:04,000 --> 00:00:09,000\n当人工智能能够理解人类情感时，我们与AI的关系会彻底改变。\n\n"
            "2\n00:00:15,000 --> 00:00:21,000\n科学家在实验室里用显微镜观察细胞分裂和基因编辑的突破。\n"
        )

        with umock.patch.object(
            clip_asset_search,
            "_plan_queries_with_llm",
            return_value=(
                {
                    1: {"library_queries": ["AI 情感对话 未来都市"]},
                    2: {"library_queries": ["实验室 显微镜 细胞分裂"]},
                },
                "mock",
            ),
        ), umock.patch.object(
            media_integrations,
            "search_film_library_shots",
            return_value={
                "shots": [
                    {
                        "shot_id": "shot-lab-01",
                        "film": "实验室纪录片",
                        "duration_sec": 5.0,
                        "timecode": "00:10 - 00:15",
                        "description": "显微镜下细胞分裂特写",
                        "score": 0.91,
                    }
                ]
            },
        ), umock.patch.object(
            media_integrations,
            "ingest_library_shot",
            return_value={
                "shot_id": "shot-lab-01",
                "virtual_path": shot_rec["path"],
                "file_url": shot_rec["url"],
                "bytes": shot_rec["bytes"],
                "proxy_path": "",
                "proxy_url": "",
                "proxy_bytes": 0,
            },
        ):
            st, _, data = self.request(
                "POST",
                "/api/v1/packaging-analyzer/auto-broll-io",
                body=json.dumps({"project_id": pid, "title": "AI永生", "start_ms": 0, "end_ms": 25000, "srt": srt}).encode("utf-8"),
                headers={"Content-Type": "application/json"},
            )
            self.assertEqual(st, 200)
            res = json.loads(data)
            self.assertTrue(res["ok"])
            self.assertEqual(res["count"], 2)
            self.assertEqual(res["project_asset_count"], 1)
            self.assertEqual(res["film_library_count"], 1)
            p0, p1 = res["placements"]
            self.assertEqual(p0["source_kind"], "project_asset")
            self.assertEqual(p0["source_in_sec"], 120.0)
            self.assertEqual(p1["source_kind"], "film_library")
            self.assertGreater(p1["timeline_start_sec"], p0["timeline_start_sec"] + p0["duration_sec"])

    def test_maji53_regression_occupied_v2_asr_cache_and_adaptive_rough_cut(self) -> None:
        import auto_broll
        import clip_asset_search
        import media_integrations
        import proxies as proxies_mod
        import range_transcribe
        import rough_cut
        from unittest import mock as umock

        # 1. Auto-B-Roll skips occupied_v2 intervals, scales long ranges beyond 10 beats, and penalizes <3.2s micro-shots
        long_srt = "\n\n".join(
            f"{i + 1}\n00:{(i * 10) // 60:02d}:{(i * 10) % 60:02d},000 --> 00:{(i * 10 + 5) // 60:02d}:{(i * 10 + 5) % 60:02d},000\n第{i + 1}段人工智能科技讨论\n"
            for i in range(30)
        )
        beats = auto_broll._build_visual_beats(
            start_sec=0.0,
            end_sec=300.0,
            srt_text=long_srt,
            advice_sentences=[],
            max_beats=0,
            occupied_v2=[(18.0, 26.0), (98.0, 108.0)],
        )
        self.assertGreater(len(beats), 10, "5-minute I/O must dynamically scale beyond hardcoded 10 beats")
        for b in beats:
            bs, be = b["timeline_start_sec"], b["timeline_start_sec"] + b["duration_sec"]
            self.assertFalse(bs < 27.0 and be > 17.0, f"Beat {bs}-{be} overlapped occupied V2 [18,26]")
            self.assertFalse(bs < 109.0 and be > 97.0, f"Beat {bs}-{be} overlapped occupied V2 [98,108]")

        # 2. range_transcribe disk cache avoids calling Whisper twice for the exact same segment
        ffmpeg = proxies_mod.find_ffmpeg()
        if ffmpeg:
            wav_p = Path(self.tmp.name) / "asr_cache_src.wav"
            subprocess.run(
                [ffmpeg, "-y", "-v", "error", "-f", "lavfi", "-i", "sine=frequency=440:duration=2.0", str(wav_p)],
                check=True,
            )
            rec = self.server.storage.ingest_local_file(wav_p, "asr_cache_src.wav")
            segs = [{"file_id": rec["id"], "source_in_sec": 0.0, "duration_sec": 2.0, "timeline_offset_sec": 0.0, "speed": 1.0}]
            with umock.patch.object(range_transcribe, "transcribe_wav_to_srt", return_value="1\n00:00:00,000 --> 00:00:01,500\n测试缓存\n") as mocked_asr:
                s1 = range_transcribe.transcribe_range(self.server.storage, segs, 0, 2000)
                s2 = range_transcribe.transcribe_range(self.server.storage, segs, 0, 2000)
                self.assertEqual(s1, s2)
                self.assertEqual(mocked_asr.call_count, 1, "Second identical ASR call must hit _asr_cache")

            # 3. Adaptive rough-cut detects pauses on audio with soft BGM floor (-24 dB) where -32 dB finds 0 pauses
            bgm_wav = Path(self.tmp.name) / "speech_over_soft_bgm.wav"
            subprocess.run(
                [
                    ffmpeg,
                    "-y",
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:duration=1.5,volume=-12dB",
                    "-f",
                    "lavfi",
                    "-i",
                    "anoisesrc=d=2.2:c=pink:r=48000:a=0.025",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=520:duration=1.5,volume=-12dB",
                    "-filter_complex",
                    "[0:a][1:a][2:a]concat=n=3:v=0:a=1[out]",
                    "-map",
                    "[out]",
                    str(bgm_wav),
                ],
                check=True,
            )
            bgm_rec = self.server.storage.ingest_local_file(bgm_wav, "speech_over_soft_bgm.wav")
            rc = rough_cut.plan_rough_cut(
                self.server.storage,
                segments=[{"file_id": bgm_rec["id"], "source_in_sec": 0.0, "duration_sec": 5.2, "timeline_start_sec": 0.0}],
                min_silence_sec=0.75,
                pad_sec=0.12,
                noise_db=-32.0,
            )
            self.assertGreaterEqual(rc["silence_count"], 1, "Adaptive threshold must detect low-energy pause over soft BGM floor")

    def test_maji54_xiaolin_packaging_blueprint_renderer_and_api(self) -> None:
        import packaging_blueprint
        import packaging_renderer
        import proxies as proxies_mod

        ffmpeg = proxies_mod.find_ffmpeg()
        if not ffmpeg:
            self.skipTest("ffmpeg required for MAJI-54 motion-graphics packaging test")

        # 1. Blueprint extracts structured data across diverse Xiaolin templates & avoids occupied_v3
        sample_srt = (
            "1\n00:00:02,000 --> 00:00:07,000\n人类生物寿命的天然天花板大约只有120岁，细胞分裂端粒会逐渐耗尽。\n\n"
            "2\n00:00:14,000 --> 00:00:20,000\n传统医疗只是修补老化的碳基身体，但是AI数字永生想把意识直接上传到云端。\n\n"
            "3\n00:00:28,000 --> 00:00:34,000\n未来学家库兹韦尔教授预测，人类即将迎来长寿逃逸速度的关键拐点。\n\n"
            "4\n00:00:42,000 --> 00:00:48,000\n从2012年CRISPR诞生，到2020年AlphaFold突破，再到2030年个性化抗衰普及。\n\n"
            "5\n00:00:56,000 --> 00:01:02,000\n如果意识真的上传到AI模型里，为什么很多人依然觉得那只是一个拷贝？\n"
        )
        bp = packaging_blueprint.build_packaging_blueprint(
            self.server.storage,
            project_id="",
            title="AI永生",
            start_ms=0,
            end_ms=65000,
            style_id="xiaolin_dark",
            srt=sample_srt,
            occupied_v3=[(26.0, 36.0)],
            max_cues=6,
        )
        self.assertTrue(bp["ok"])
        self.assertGreaterEqual(bp["cue_count"], 3)
        tpls = {c["template"] for c in bp["cues"]}
        self.assertIn("data_metric", tpls, "Numeric sentence must trigger data_metric")
        # Must strictly avoid occupied_v3 [26, 36]
        for c in bp["cues"]:
            cs, ce = c["timeline_start_sec"], c["timeline_end_sec"]
            self.assertFalse(cs < 36.3 and ce > 25.7, f"Cue {cs}-{ce} overlapped occupied V3 [26,36]")

        # 2. End-to-end API POST /api/v1/packaging-analyzer/auto-package-io renders real H.264 MP4s + A2 SFX WAVs
        st, _, data = self.request(
            "POST",
            "/api/v1/packaging-analyzer/auto-package-io",
            body=json.dumps(
                {
                    "project_id": "",
                    "title": "AI永生",
                    "start_ms": 0,
                    "end_ms": 40000,
                    "style_id": "xiaolin_dark",
                    "srt": sample_srt,
                    "occupied_v2": [[13.0, 21.0]],
                    "max_cues": 2,
                }
            ).encode("utf-8"),
            headers={"Content-Type": "application/json"},
        )
        self.assertEqual(st, 200)
        res = json.loads(data)
        self.assertTrue(res["ok"])
        self.assertEqual(len(res["placements"]), 2)
        for p in res["placements"]:
            self.assertTrue(p["virtual_path"].startswith("/server-files/"))
            self.assertTrue(p["sfx_virtual_path"].startswith("/server-files/"))
            self.assertTrue(p["sfx_url"].startswith("/api/v1/storage/files/"), f"sfx_url missing: {p}")
            self.assertGreater(p["sfx_bytes"], 1000)
            mp4_path, _, _ = self.server.storage.resolve_file(p["file_id"])
            self.assertTrue(mp4_path.is_file())
            self.assertGreater(mp4_path.stat().st_size, 4000)
            probe = proxies_mod.probe_media(mp4_path)
            self.assertTrue(probe["has_video"])
            self.assertGreaterEqual(probe["duration"], 2.0)

    def test_maji57_default_analyzer_v2_port_8770_and_240s_timeout(self) -> None:
        self.assertEqual(majitv_server.DEFAULT_ANALYZER_URL, "http://127.0.0.1:8770")
        self.assertIn("2号AI包装系统", majitv_server.DEFAULT_ANALYZER_START_SCRIPT)
        self.assertGreaterEqual(majitv_server.ANALYZER_TIMEOUT_SEC, 240)

    def test_maji59_stored_media_sends_no_store_and_vary_range(self) -> None:
        src = Path(self.tmp.name) / "range_cache_guard.mp4"
        src.write_bytes(b"0123456789ABCDEF" * 64)
        rec = self.server.storage.ingest_local_file(src, "range_cache_guard.mp4")
        st, hdrs, _ = self.request("GET", rec["url"], headers={"Range": "bytes=16-63"})
        self.assertEqual(st, 206)
        self.assertIn("no-store", hdrs.get("Cache-Control", "").lower())
        self.assertIn("range", hdrs.get("Vary", "").lower())


if __name__ == "__main__":
    unittest.main()
