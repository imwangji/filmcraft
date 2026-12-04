"""Tests for separated server storage and HTTP endpoints in FilmCraft MAJI TV."""

from http.client import HTTPConnection
import json
from pathlib import Path
import tempfile
import threading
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
            projects_dir, files_dir = storage.resolve_storage_dirs(release)
            self.assertEqual(projects_dir, (root / "projects").resolve())
            self.assertEqual(files_dir, (root / "files").resolve())
            self.assertTrue(projects_dir.is_dir())
            self.assertTrue(files_dir.is_dir())

    def test_rejects_storage_inside_deployment_or_nested(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "majitv-server"
            app = root / "app"
            release = app / "releases" / "20261204-175000000Z-abcdef1"
            release.mkdir(parents=True)
            with self.assertRaises(ValueError):
                storage.resolve_storage_dirs(release, projects_dir=app / "projects", files_dir=root / "files")
            with self.assertRaises(ValueError):
                storage.resolve_storage_dirs(release, projects_dir=root / "data", files_dir=root / "data" / "files")
            with self.assertRaises(ValueError):
                storage.resolve_storage_dirs(release, projects_dir=root / "shared", files_dir=root / "shared")


class ServerApiTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        root = Path(self.tmp.name) / "majitv-server"
        self.release = root / "app" / "releases" / "20261204-175000000Z-abcdef1"
        (self.release / "www").mkdir(parents=True)
        (self.release / "www" / "index.html").write_text("<!doctype html><title>test</title>", encoding="utf-8")
        self.projects_dir = root / "projects"
        self.files_dir = root / "files"
        self.server = majitv_server.build_server(
            release=self.release,
            port=0,
            projects_dir=self.projects_dir,
            files_dir=self.files_dir,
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


if __name__ == "__main__":
    unittest.main()
