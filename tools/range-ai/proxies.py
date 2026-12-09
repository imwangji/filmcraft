"""Server-side 720p editing proxy generator for FilmCraft MAJI TV.

Generates small, crisp, fast-seeking 720p H.264 MP4 proxies (`-bf 0`, ~1s GOP,
`-movflags +faststart`) in the separated `FILMCRAFT_PROXIES_DIR` cache while
keeping full-resolution originals untouched in `FILMCRAFT_FILES_DIR` for AI
analysis and final rendering.
"""

from __future__ import annotations

from concurrent.futures import Future, ThreadPoolExecutor
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import re
import secrets
import shutil
import subprocess
import threading
import time
from urllib.parse import quote

import gateway

ITEM_ID = re.compile(r"^[0-9]{8}-[0-9]{6}-[0-9a-f]{8}$")
PROXY_PREFIX = "/server-proxies/"
VIDEO_EXTENSIONS = {
    ".mp4",
    ".m4v",
    ".mov",
    ".mkv",
    ".webm",
    ".avi",
    ".mts",
    ".m2ts",
    ".ts",
    ".flv",
    ".wmv",
    ".mxf",
}


def utc_now() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def is_video_filename(filename: str | None) -> bool:
    if not filename:
        return False
    return Path(filename).suffix.lower() in VIDEO_EXTENSIONS


def proxy_filename_for(source_name: str) -> str:
    stem = Path(source_name).stem.strip(" .") or "clip"
    if len(stem) > 120:
        stem = stem[:120]
    return f"{stem}_720p.mp4"


def virtual_proxy_path(file_id: str, proxy_name: str) -> str:
    return f"{PROXY_PREFIX}{file_id}/{proxy_name}"


def proxy_api_url(file_id: str, proxy_name: str) -> str:
    return f"/api/v1/storage/proxies/{file_id}/{quote(proxy_name, safe='')}"


def _parse_rate(raw: str | None) -> float:
    if not raw or raw == "0/0":
        return 30.0
    if "/" in raw:
        num_s, den_s = raw.split("/", 1)
        try:
            num = float(num_s)
            den = float(den_s)
            if den > 0 and num > 0:
                return max(1.0, min(120.0, num / den))
        except ValueError:
            return 30.0
    try:
        val = float(raw)
        if val > 0:
            return max(1.0, min(120.0, val))
    except ValueError:
        pass
    return 30.0


def _atomic_write_json(target: Path, payload: dict) -> None:
    target.parent.mkdir(parents=True, exist_ok=True)
    tmp = target.parent / f".{target.name}.{secrets.token_hex(6)}.tmp"
    try:
        with open(tmp, "wb") as handle:
            handle.write(json.dumps(payload, ensure_ascii=False, indent=2).encode("utf-8"))
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(tmp, target)
    except OSError:
        tmp.unlink(missing_ok=True)
        raise


def _find_binary(env_key: str, default_name: str) -> str | None:
    configured = os.environ.get(env_key)
    if configured:
        return configured
    return shutil.which(default_name)


def find_ffmpeg() -> str | None:
    return _find_binary("FILMCRAFT_FFMPEG_BIN", "ffmpeg")


def find_ffprobe() -> str | None:
    return _find_binary("FILMCRAFT_FFPROBE_BIN", "ffprobe")


def probe_media(source_path: Path) -> dict:
    ffprobe = _find_binary("FILMCRAFT_FFPROBE_BIN", "ffprobe")
    if not ffprobe:
        return {"duration": 0.0, "fps": 30.0, "has_video": True, "has_audio": True}
    cmd = [
        ffprobe,
        "-v",
        "error",
        "-print_format",
        "json",
        "-show_format",
        "-show_streams",
        str(source_path),
    ]
    try:
        proc = subprocess.run(cmd, capture_output=True, text=True, timeout=30, check=False)
    except (OSError, subprocess.SubprocessError):
        return {"duration": 0.0, "fps": 30.0, "has_video": True, "has_audio": True}
    if proc.returncode != 0:
        return {"duration": 0.0, "fps": 30.0, "has_video": True, "has_audio": True}
    try:
        info = json.loads(proc.stdout)
    except json.JSONDecodeError:
        return {"duration": 0.0, "fps": 30.0, "has_video": True, "has_audio": True}

    streams = info.get("streams") or []
    video_stream = next((s for s in streams if s.get("codec_type") == "video" and s.get("disposition", {}).get("attached_pic") != 1), None)
    audio_stream = next((s for s in streams if s.get("codec_type") == "audio"), None)
    duration = 0.0
    for candidate in (
        (info.get("format") or {}).get("duration"),
        video_stream.get("duration") if isinstance(video_stream, dict) else None,
    ):
        try:
            if candidate is not None and float(candidate) > 0:
                duration = float(candidate)
                break
        except (TypeError, ValueError):
            pass
    fps = 30.0
    if isinstance(video_stream, dict):
        fps = _parse_rate(video_stream.get("avg_frame_rate") or video_stream.get("r_frame_rate"))
    return {
        "duration": duration,
        "fps": fps,
        "has_video": video_stream is not None,
        "has_audio": audio_stream is not None,
    }


def build_ffmpeg_args(
    ffmpeg: str,
    source_path: Path,
    output_path: Path,
    probe: dict,
    *,
    use_nvenc: bool,
) -> list[str]:
    """Build FFmpeg arguments for a crisp, fast-seeking 720p H.264 editing proxy."""
    fps = float(probe.get("fps") or 30.0)
    # 0.5s keyframe interval (clamped 12..15 frames) paired with `-bf 0` cuts worst-case
    # random scrubbing decode depth in half while keeping 720p proxy files compact.
    gop = max(12, min(15, int(round(fps * 0.5))))
    # Keep aspect ratio, cap the shorter side at 720px, never upscale, ensure even dimensions.
    scale_filter = "scale='if(gte(iw,ih),-2,min(720,iw))':'if(gte(iw,ih),min(720,ih),-2)'"

    args = [
        ffmpeg,
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-i",
        str(source_path),
        "-map",
        "0:v:0",
        "-vf",
        scale_filter,
        "-pix_fmt",
        "yuv420p",
        "-bf",
        "0",
        "-g",
        str(gop),
    ]
    if use_nvenc:
        args.extend(
            [
                "-c:v",
                "h264_nvenc",
                "-preset",
                "p4",
                "-rc",
                "vbr",
                "-cq",
                "23",
                "-b:v",
                "1800k",
                "-maxrate",
                "2400k",
                "-bufsize",
                "4800k",
            ]
        )
    else:
        args.extend(
            [
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-crf",
                "21",
                "-maxrate",
                "2000k",
                "-bufsize",
                "4000k",
                "-keyint_min",
                str(gop),
                "-sc_threshold",
                "0",
            ]
        )

    if probe.get("has_audio"):
        args.extend(["-map", "0:a:0?", "-c:a", "aac", "-b:a", "128k", "-ar", "48000", "-ac", "2"])
    else:
        args.append("-an")

    args.extend(["-movflags", "+faststart", "-progress", "pipe:1", "-nostats", str(output_path)])
    return args


class ProxyManager:
    """Manages background 720p proxy generation and status tracking under `proxies_root`."""

    def __init__(self, proxies_root: Path, max_workers: int = 2):
        self.proxies_root = proxies_root.resolve()
        self.proxies_root.mkdir(parents=True, exist_ok=True)
        self._lock = threading.Lock()
        self._executor = ThreadPoolExecutor(max_workers=max(1, max_workers), thread_name_prefix="majitv-proxy")
        self._futures: dict[str, Future] = {}
        self._shutdown = False
        self._nvenc_available = os.environ.get("FILMCRAFT_PROXY_ENCODER", "auto").lower() != "cpu"

    def shutdown(self) -> None:
        with self._lock:
            self._shutdown = True
        self._executor.shutdown(wait=True, cancel_futures=True)

    def _proxy_dir(self, file_id: str) -> Path:
        if not ITEM_ID.fullmatch(file_id):
            raise gateway.Failure("文件标识无效。", 400)
        folder = (self.proxies_root / file_id).resolve()
        if folder.parent != self.proxies_root:
            raise gateway.Failure("代理路径无效。", 400)
        return folder

    def _read_status_file(self, folder: Path) -> dict | None:
        status_file = folder / "status.json"
        if not status_file.is_file():
            return None
        try:
            data = json.loads(status_file.read_text(encoding="utf-8"))
            return data if isinstance(data, dict) else None
        except (OSError, json.JSONDecodeError):
            return None

    def _write_status(self, folder: Path, payload: dict) -> dict:
        payload = {**payload, "updated_at": utc_now()}
        _atomic_write_json(folder / "status.json", payload)
        return payload

    def get_status(self, file_id: str, source_name: str | None = None) -> dict:
        folder = self._proxy_dir(file_id)
        with self._lock:
            saved = self._read_status_file(folder)
            if saved is not None:
                if saved.get("status") == "ready":
                    name = saved.get("name")
                    if isinstance(name, str) and (folder / name).is_file():
                        saved["bytes"] = (folder / name).stat().st_size
                        return saved
                    # Proxy file was cleared externally; report missing so it can be regenerated.
                    return {"file_id": file_id, "status": "missing", "progress": 0.0}
                if saved.get("status") in {"queued", "running"} and file_id not in self._futures:
                    # Stale status left over from a previous server restart.
                    return {"file_id": file_id, "status": "missing", "progress": 0.0}
                return saved
        if source_name is not None and not is_video_filename(source_name):
            return {"file_id": file_id, "status": "skipped", "progress": 1.0}
        return {"file_id": file_id, "status": "missing", "progress": 0.0}

    def list_ready(self) -> list[dict]:
        items: list[dict] = []
        if not self.proxies_root.is_dir():
            return items
        for entry in self.proxies_root.iterdir():
            if not entry.is_dir() or not ITEM_ID.fullmatch(entry.name):
                continue
            status = self.get_status(entry.name)
            if status.get("status") == "ready":
                items.append(status)
        items.sort(key=lambda item: (item.get("updated_at", ""), item.get("file_id", "")), reverse=True)
        return items

    def ensure(self, file_id: str, source_path: Path, source_name: str) -> dict:
        if not is_video_filename(source_name):
            return {"file_id": file_id, "status": "skipped", "progress": 1.0}
        folder = self._proxy_dir(file_id)
        proxy_name = proxy_filename_for(source_name)
        target = folder / proxy_name

        with self._lock:
            if self._shutdown:
                return {"file_id": file_id, "status": "failed", "progress": 0.0, "error": "服务正在关闭。"}
            if target.is_file():
                size = target.stat().st_size
                record = {
                    "file_id": file_id,
                    "status": "ready",
                    "progress": 1.0,
                    "name": proxy_name,
                    "path": virtual_proxy_path(file_id, proxy_name),
                    "url": proxy_api_url(file_id, proxy_name),
                    "bytes": size,
                }
                return self._write_status(folder, record)
            active = self._futures.get(file_id)
            if active is not None and not active.done():
                saved = self._read_status_file(folder)
                if saved is not None:
                    return saved
            queued = self._write_status(
                folder,
                {
                    "file_id": file_id,
                    "status": "queued",
                    "progress": 0.0,
                    "name": proxy_name,
                    "path": virtual_proxy_path(file_id, proxy_name),
                    "url": proxy_api_url(file_id, proxy_name),
                    "bytes": 0,
                },
            )
            future = self._executor.submit(self._transcode_worker, file_id, source_path, folder, proxy_name)
            self._futures[file_id] = future
            return queued

    def resolve_proxy(self, file_id: str, requested_name: str | None = None) -> tuple[Path, str, int]:
        folder = self._proxy_dir(file_id)
        if not folder.is_dir():
            raise gateway.Failure("找不到该素材的流畅代理文件。", 404)
        if requested_name:
            candidate = (folder / Path(requested_name).name).resolve()
            if candidate.parent == folder and candidate.is_file() and candidate.suffix.lower() == ".mp4" and not candidate.name.startswith("."):
                return candidate, candidate.name, candidate.stat().st_size
        for child in folder.iterdir():
            if child.is_file() and child.suffix.lower() == ".mp4" and not child.name.startswith("."):
                return child, child.name, child.stat().st_size
        raise gateway.Failure("找不到该素材的流畅代理文件。", 404)

    def _transcode_worker(self, file_id: str, source_path: Path, folder: Path, proxy_name: str) -> None:
        try:
            ffmpeg = _find_binary("FILMCRAFT_FFMPEG_BIN", "ffmpeg")
            if not ffmpeg:
                with self._lock:
                    self._write_status(folder, {"file_id": file_id, "status": "failed", "progress": 0.0, "error": "服务器未安装 FFmpeg，无法生成流畅代理。"})
                return

            probe = probe_media(source_path)
            if not probe.get("has_video"):
                with self._lock:
                    self._write_status(folder, {"file_id": file_id, "status": "skipped", "progress": 1.0})
                return

            with self._lock:
                self._write_status(
                    folder,
                    {
                        "file_id": file_id,
                        "status": "running",
                        "progress": 0.01,
                        "name": proxy_name,
                        "path": virtual_proxy_path(file_id, proxy_name),
                        "url": proxy_api_url(file_id, proxy_name),
                        "bytes": 0,
                    },
                )
                try_nvenc = self._nvenc_available

            tmp_output = folder / f".proxy-{secrets.token_hex(6)}.mp4"
            final_output = folder / proxy_name
            duration_us = max(0.0, float(probe.get("duration") or 0.0) * 1_000_000.0)
            last_report = [0.0, 0.0]

            def report_progress(fraction: float) -> None:
                now = time.monotonic()
                clamped = max(0.01, min(0.99, fraction))
                if clamped - last_report[0] >= 0.02 or now - last_report[1] >= 0.4:
                    last_report[0] = clamped
                    last_report[1] = now
                    with self._lock:
                        self._write_status(
                            folder,
                            {
                                "file_id": file_id,
                                "status": "running",
                                "progress": round(clamped, 3),
                                "name": proxy_name,
                                "path": virtual_proxy_path(file_id, proxy_name),
                                "url": proxy_api_url(file_id, proxy_name),
                                "bytes": 0,
                            },
                        )

            ok, stderr = self._run_ffmpeg(ffmpeg, source_path, tmp_output, probe, duration_us, use_nvenc=try_nvenc, on_progress=report_progress)
            if not ok and try_nvenc:
                tmp_output.unlink(missing_ok=True)
                with self._lock:
                    self._nvenc_available = False
                ok, stderr = self._run_ffmpeg(ffmpeg, source_path, tmp_output, probe, duration_us, use_nvenc=False, on_progress=report_progress)

            if not ok or not tmp_output.is_file() or tmp_output.stat().st_size == 0:
                tmp_output.unlink(missing_ok=True)
                detail = (stderr or "FFmpeg 转码失败").strip().splitlines()[-1][:200]
                with self._lock:
                    self._write_status(folder, {"file_id": file_id, "status": "failed", "progress": 0.0, "error": f"生成流畅代理失败：{detail}"})
                return

            os.replace(tmp_output, final_output)
            size = final_output.stat().st_size
            with self._lock:
                self._write_status(
                    folder,
                    {
                        "file_id": file_id,
                        "status": "ready",
                        "progress": 1.0,
                        "name": proxy_name,
                        "path": virtual_proxy_path(file_id, proxy_name),
                        "url": proxy_api_url(file_id, proxy_name),
                        "bytes": size,
                    },
                )
        except Exception as exc:  # noqa: BLE001
            with self._lock:
                self._write_status(folder, {"file_id": file_id, "status": "failed", "progress": 0.0, "error": f"生成流畅代理异常：{exc}"})
        finally:
            with self._lock:
                self._futures.pop(file_id, None)

    def _run_ffmpeg(
        self,
        ffmpeg: str,
        source_path: Path,
        output_path: Path,
        probe: dict,
        duration_us: float,
        *,
        use_nvenc: bool,
        on_progress,
    ) -> tuple[bool, str]:
        args = build_ffmpeg_args(ffmpeg, source_path, output_path, probe, use_nvenc=use_nvenc)
        try:
            with subprocess.Popen(
                args,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                encoding="utf-8",
                errors="replace",
            ) as proc:
                if proc.stdout is not None:
                    for line in proc.stdout:
                        line = line.strip()
                        if duration_us > 0 and line.startswith("out_time_us="):
                            try:
                                out_us = int(line.split("=", 1)[1])
                                if out_us > 0:
                                    on_progress(out_us / duration_us)
                            except ValueError:
                                pass
                        elif line == "progress=end":
                            on_progress(0.99)
                stderr = proc.stderr.read() if proc.stderr is not None else ""
                code = proc.wait()
                return code == 0, stderr
        except OSError as exc:
            return False, str(exc)
