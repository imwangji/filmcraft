"""Extract timeline I/O range audio from already-uploaded server files and transcribe to SRT.

The MAJI TV web editor already stores every uploaded media file on disk under
`FILMCRAFT_FILES_DIR/<file_id>/`. When the user marks an In/Out range on the
timeline and clicks "AI Editing Advice", the frontend sends only the segment
file IDs and timestamps; this module cuts/mixes that exact range with ffmpeg
and runs local faster-whisper (CUDA float16 when available, CPU int8 fallback)
to produce millisecond-accurate SRT aligned to the original sequence timeline.
"""

from __future__ import annotations

import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import site
import subprocess
import tempfile
import threading
from typing import Any

import gateway
import storage

MAX_RANGE_SECONDS = 30 * 60.0
MAX_SEGMENTS = 64
SERVER_FILE_RE = re.compile(r"^/server-files/([^/]+)/")

_MODEL_LOCK = threading.Lock()
_CACHED_MODEL: Any = None
_CACHED_DEVICE: str = ""
_DLL_HANDLES: list[Any] = []


def _register_nvidia_dll_dirs() -> None:
    """Register pip-installed nvidia/*/bin directories on Windows so cublas64_12 / cudnn64_9 load."""
    if os.name != "nt":
        return
    roots: list[str] = []
    try:
        roots.extend(site.getsitepackages())
    except Exception:
        pass
    try:
        user_site = site.getusersitepackages()
        if isinstance(user_site, str):
            roots.append(user_site)
    except Exception:
        pass
    seen: set[str] = set()
    path_parts = os.environ.get("PATH", "").split(os.pathsep)
    added_to_path: list[str] = []
    for root in roots:
        nvidia_dir = Path(root) / "nvidia"
        if not nvidia_dir.is_dir():
            continue
        for sub in nvidia_dir.iterdir():
            bin_dir = sub / "bin"
            if not bin_dir.is_dir():
                continue
            resolved = str(bin_dir.resolve())
            if resolved in seen:
                continue
            seen.add(resolved)
            if hasattr(os, "add_dll_directory"):
                try:
                    _DLL_HANDLES.append(os.add_dll_directory(resolved))
                except OSError:
                    pass
            if resolved not in path_parts:
                added_to_path.append(resolved)
    if added_to_path:
        os.environ["PATH"] = os.pathsep.join(added_to_path + path_parts)


def format_srt_timestamp(ms: int) -> str:
    ms = max(0, int(ms))
    hours = ms // 3_600_000
    minutes = (ms % 3_600_000) // 60_000
    seconds = (ms % 60_000) // 1_000
    millis = ms % 1_000
    return f"{hours:02d}:{minutes:02d}:{seconds:02d},{millis:03d}"


def extract_file_id(segment: dict[str, Any]) -> str:
    raw = segment.get("file_id")
    if isinstance(raw, str) and raw.strip():
        return raw.strip()
    media_path = segment.get("media_path")
    if isinstance(media_path, str):
        match = SERVER_FILE_RE.match(media_path.strip())
        if match:
            return match.group(1)
    raise gateway.Failure("所选区间内的素材尚未上传到服务器，请先等待上传完成。", 400)


def _atempo_chain(speed: float) -> list[str]:
    """Chain ffmpeg atempo filters (each stage supports 0.5..2.0)."""
    speed = max(0.25, min(4.0, float(speed)))
    if abs(speed - 1.0) < 1e-3:
        return []
    parts: list[str] = []
    remaining = speed
    while remaining > 2.0:
        parts.append("atempo=2.0")
        remaining /= 2.0
    while remaining < 0.5:
        parts.append("atempo=0.5")
        remaining /= 0.5
    parts.append(f"atempo={remaining:.4f}")
    return parts


def build_ffmpeg_extract_cmd(
    ffmpeg_bin: str,
    resolved_segments: list[dict[str, Any]],
    range_duration_sec: float,
    output_wav: Path,
) -> list[str]:
    """Build an ffmpeg command that extracts and mixes the exact timeline range into 16kHz mono WAV."""
    if not resolved_segments:
        raise gateway.Failure("所选时间区间内没有可用的音视频片段。", 400)

    if len(resolved_segments) == 1:
        seg = resolved_segments[0]
        speed = float(seg["speed"])
        offset = float(seg["timeline_offset_sec"])
        if abs(speed - 1.0) < 1e-3 and offset <= 0.01:
            return [
                ffmpeg_bin,
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-ss",
                f"{float(seg['source_in_sec']):.3f}",
                "-t",
                f"{float(seg['duration_sec']):.3f}",
                "-i",
                str(seg["path"]),
                "-vn",
                "-ac",
                "1",
                "-ar",
                "16000",
                "-c:a",
                "pcm_s16le",
                str(output_wav),
            ]

    cmd = [ffmpeg_bin, "-hide_banner", "-loglevel", "error", "-y"]
    filters: list[str] = []
    labels: list[str] = []
    for idx, seg in enumerate(resolved_segments):
        speed = max(0.25, min(4.0, float(seg["speed"])))
        duration = max(0.05, float(seg["duration_sec"]))
        source_in = max(0.0, float(seg["source_in_sec"]))
        source_dur = duration * speed
        delay_ms = max(0, int(round(float(seg["timeline_offset_sec"]) * 1000.0)))
        cmd.extend(["-ss", f"{source_in:.3f}", "-t", f"{source_dur:.3f}", "-i", str(seg["path"])])
        chain = ["aformat=sample_fmts=fltp:sample_rates=16000:channel_layouts=mono"]
        chain.extend(_atempo_chain(speed))
        chain.append(f"atrim=duration={duration:.3f}")
        chain.append("asetpts=PTS-STARTPTS")
        if delay_ms > 0:
            chain.append(f"adelay={delay_ms}|{delay_ms}")
        label = f"[a{idx}]"
        filters.append(f"[{idx}:a]{','.join(chain)}{label}")
        labels.append(label)

    if len(labels) == 1:
        filters.append(f"{labels[0]}atrim=duration={range_duration_sec:.3f}[aout]")
    else:
        filters.append(
            f"{''.join(labels)}amix=inputs={len(labels)}:duration=longest:normalize=0,"
            f"atrim=duration={range_duration_sec:.3f}[aout]"
        )

    cmd.extend([
        "-filter_complex",
        ";".join(filters),
        "-map",
        "[aout]",
        "-ac",
        "1",
        "-ar",
        "16000",
        "-c:a",
        "pcm_s16le",
        str(output_wav),
    ])
    return cmd


def _load_whisper_model(*, force_cpu: bool = False):
    global _CACHED_MODEL, _CACHED_DEVICE
    with _MODEL_LOCK:
        if _CACHED_MODEL is not None and (not force_cpu or _CACHED_DEVICE == "cpu"):
            return _CACHED_MODEL
        _register_nvidia_dll_dirs()
        try:
            import ctranslate2
            from faster_whisper import WhisperModel
        except ImportError:
            raise gateway.Failure("服务端未安装 faster-whisper，请先安装或手动粘贴字幕。", 503) from None

        override = os.environ.get("FILMCRAFT_WHISPER_MODEL", "").strip()
        has_cuda = False
        if not force_cpu:
            try:
                has_cuda = ctranslate2.get_cuda_device_count() > 0
            except Exception:
                has_cuda = False

        candidates: list[tuple[str, str, str]] = []
        if override:
            if has_cuda:
                candidates.append((override, "cuda", "float16"))
            candidates.append((override, "cpu", "int8"))
        else:
            if has_cuda:
                candidates.append(("mobiuslabsgmbh/faster-whisper-large-v3-turbo", "cuda", "float16"))
                candidates.append(("Systran/faster-whisper-small", "cuda", "float16"))
            candidates.append(("Systran/faster-whisper-small", "cpu", "int8"))
            candidates.append(("mobiuslabsgmbh/faster-whisper-large-v3-turbo", "cpu", "int8"))

        last_err: Exception | None = None
        for model_name, device, compute_type in candidates:
            try:
                _CACHED_MODEL = WhisperModel(
                    model_name,
                    device=device,
                    compute_type=compute_type,
                    local_files_only=True,
                )
                _CACHED_DEVICE = device
                return _CACHED_MODEL
            except Exception as exc:
                last_err = exc
        raise gateway.Failure(f"本机语音识别模型加载失败：{last_err}", 503) from None


def _run_transcribe(model: Any, wav_path: Path) -> list[Any]:
    segments_iter, _info = model.transcribe(
        str(wav_path),
        language="zh",
        vad_filter=True,
        vad_parameters={"min_silence_duration_ms": 400},
        initial_prompt="以下是普通话口播视频，请使用简体中文和标准标点符号。",
    )
    return list(segments_iter)


def transcribe_wav_to_srt(wav_path: Path, range_start_ms: int) -> str:
    """Transcribe a 16kHz mono WAV into SRT aligned to `range_start_ms` on the sequence timeline."""
    model = _load_whisper_model()
    try:
        with _MODEL_LOCK:
            items = _run_transcribe(model, wav_path)
    except RuntimeError:
        if _CACHED_DEVICE == "cuda":
            model = _load_whisper_model(force_cpu=True)
            with _MODEL_LOCK:
                items = _run_transcribe(model, wav_path)
        else:
            raise

    entries: list[str] = []
    idx = 0
    for seg in items:
        text = (seg.text or "").strip()
        if not text:
            continue
        idx += 1
        start_ms = range_start_ms + max(0, int(round(float(seg.start) * 1000.0)))
        end_ms = range_start_ms + max(0, int(round(float(seg.end) * 1000.0)))
        if end_ms <= start_ms:
            end_ms = start_ms + 200
        entries.append(f"{idx}\n{format_srt_timestamp(start_ms)} --> {format_srt_timestamp(end_ms)}\n{text}\n")

    if not entries:
        raise gateway.Failure("所选时间区间内未识别到清晰人声口播，请在面板中手动粘贴口播稿或 SRT。", 400)
    return "\n".join(entries)


def transcribe_range(
    store: storage.Storage,
    segments: list[dict[str, Any]],
    range_start_ms: int,
    range_end_ms: int,
) -> str:
    """Cut/mix the requested `[range_start_ms, range_end_ms]` from server media files and transcribe to SRT."""
    if not isinstance(range_start_ms, int) or not isinstance(range_end_ms, int) or range_start_ms < 0 or range_end_ms <= range_start_ms:
        raise gateway.Failure("无效的时间线起止时间戳。", 400)
    range_duration_sec = (range_end_ms - range_start_ms) / 1000.0
    if range_duration_sec > MAX_RANGE_SECONDS:
        raise gateway.Failure("单次自动语音分析最长支持 30 分钟，请缩小 I/O 区间。", 400)
    if not isinstance(segments, list) or not segments:
        raise gateway.Failure("所选时间区间内没有可用的音视频片段。", 400)
    if len(segments) > MAX_SEGMENTS:
        raise gateway.Failure("所选区间内片段过多，请缩小 I/O 区间后重试。", 400)

    ffmpeg_bin = shutil.which("ffmpeg")
    if not ffmpeg_bin:
        raise gateway.Failure("服务端未找到 ffmpeg，无法自动切取区间音频。", 503)

    resolved: list[dict[str, Any]] = []
    for seg in segments:
        if not isinstance(seg, dict):
            raise gateway.Failure("片段参数格式错误。", 400)
        file_id = extract_file_id(seg)
        file_path, _name, _size = store.resolve_file(file_id)
        try:
            source_in_sec = float(seg.get("source_in_sec", 0.0))
            duration_sec = float(seg.get("duration_sec", 0.0))
            timeline_offset_sec = float(seg.get("timeline_offset_sec", 0.0))
            speed = float(seg.get("speed", 1.0))
        except (TypeError, ValueError):
            raise gateway.Failure("片段时间戳参数无效。", 400) from None
        if source_in_sec < 0 or duration_sec <= 0.02 or timeline_offset_sec < 0 or speed <= 0:
            continue
        resolved.append({
            "path": file_path,
            "source_in_sec": source_in_sec,
            "duration_sec": duration_sec,
            "timeline_offset_sec": timeline_offset_sec,
            "speed": speed,
        })

    if not resolved:
        raise gateway.Failure("所选时间区间内没有有效的音视频片段。", 400)

    # Deterministic disk cache keyed on exact file identity + timestamps so repeated runs are instant (<5ms)
    cache_dir = store.projects_root / "_asr_cache"
    cache_key_parts = []
    for seg in resolved:
        p = Path(seg["path"])
        try:
            st = p.stat()
            sig = (str(p.name), st.st_size, int(st.st_mtime))
        except OSError:
            sig = (str(p.name), 0, 0)
        cache_key_parts.append(
            [
                sig[0],
                sig[1],
                sig[2],
                round(float(seg["source_in_sec"]), 3),
                round(float(seg["duration_sec"]), 3),
                round(float(seg["timeline_offset_sec"]), 3),
                round(float(seg["speed"]), 3),
            ]
        )
    digest = hashlib.sha256(
        json.dumps([range_start_ms, range_end_ms, cache_key_parts], separators=(",", ":")).encode("utf-8")
    ).hexdigest()[:24]
    cache_file = cache_dir / f"{digest}.srt"
    if cache_file.is_file():
        try:
            cached_srt = cache_file.read_text(encoding="utf-8")
            if cached_srt.strip():
                return cached_srt
        except OSError:
            pass

    with tempfile.TemporaryDirectory(prefix="filmcraft-range-asr-") as tmp:
        wav_path = Path(tmp) / "range.wav"
        cmd = build_ffmpeg_extract_cmd(ffmpeg_bin, resolved, range_duration_sec, wav_path)
        proc = subprocess.run(cmd, capture_output=True, text=True, timeout=120, check=False)
        if proc.returncode != 0 or not wav_path.is_file() or wav_path.stat().st_size <= 44:
            detail = (proc.stderr or "").strip()
            if "does not contain any stream" in detail or "matches no streams" in detail:
                raise gateway.Failure("所选区间内的视频素材没有音轨，无法自动识别口播，请在面板中手动粘贴口播稿或 SRT。", 400)
            raise gateway.Failure(f"切取区间音频失败：{detail[:240] or 'ffmpeg 返回异常'}", 500)
        srt_out = transcribe_wav_to_srt(wav_path, range_start_ms)
        try:
            cache_dir.mkdir(parents=True, exist_ok=True)
            cache_file.write_text(srt_out, encoding="utf-8")
        except OSError:
            pass
        return srt_out
