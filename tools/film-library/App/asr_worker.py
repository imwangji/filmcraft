"""Standalone local GPU Whisper ASR worker for FilmLibrary.

Invoked as a short-lived subprocess by `analyzer.py` when a newly ingested video
has an audio stream but no external or embedded subtitle track. Running ASR in
its own process lets `analyzer.py` stop `llama-server` first, run GPU
`faster-whisper`, write the cached SRT, and exit immediately so 100% of GPU
VRAM is released back before `Qwen3VL-4B` starts describing shots.
"""

from __future__ import annotations

import argparse
import os
from pathlib import Path
import site
import sys
from typing import Any

_DLL_HANDLES: list[Any] = []


def register_nvidia_dll_dirs() -> None:
    """Register pip-installed nvidia/*/bin directories on Windows for CUDA 12 / cuDNN 9."""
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


def load_model(model_override: str = "", force_cpu: bool = False):
    register_nvidia_dll_dirs()
    import ctranslate2
    from faster_whisper import WhisperModel

    override = (
        model_override.strip()
        or os.environ.get("FILM_LIBRARY_ASR_MODEL", "").strip()
        or os.environ.get("FILMCRAFT_WHISPER_MODEL", "").strip()
    )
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
            model = WhisperModel(
                model_name,
                device=device,
                compute_type=compute_type,
                local_files_only=True,
            )
            return model, model_name, device
        except Exception as exc:
            last_err = exc
    raise RuntimeError(f"无法加载本地 faster-whisper 模型: {last_err}")


def transcribe_audio_to_srt(
    audio_path: Path,
    model_override: str = "",
    language: str = "",
) -> tuple[str, str, str]:
    model, model_name, device = load_model(model_override=model_override, force_cpu=False)

    def _run(active_model):
        kwargs: dict[str, Any] = {
            "vad_filter": True,
            "vad_parameters": {"min_silence_duration_ms": 400},
            "condition_on_previous_text": False,
            "beam_size": 1,
        }
        if language.strip():
            kwargs["language"] = language.strip()
        segments_iter, info = active_model.transcribe(str(audio_path), **kwargs)
        return list(segments_iter), getattr(info, "language", "") or ""

    try:
        items, detected_lang = _run(model)
    except RuntimeError:
        if device == "cuda":
            model, model_name, device = load_model(model_override=model_override, force_cpu=True)
            items, detected_lang = _run(model)
        else:
            raise

    entries: list[str] = []
    idx = 0
    for seg in items:
        text = " ".join((seg.text or "").split())
        if not text:
            continue
        idx += 1
        start_ms = max(0, int(round(float(seg.start) * 1000.0)))
        end_ms = max(start_ms + 200, int(round(float(seg.end) * 1000.0)))
        entries.append(f"{idx}\n{format_srt_timestamp(start_ms)} --> {format_srt_timestamp(end_ms)}\n{text}\n")
    return "\n".join(entries), detected_lang, f"{model_name}@{device}"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="FilmLibrary offline Whisper ASR worker")
    parser.add_argument("--input", required=True, help="Path to 16kHz mono WAV audio file")
    parser.add_argument("--output", required=True, help="Path to output SRT file")
    parser.add_argument("--model", default="", help="Optional faster-whisper model override")
    parser.add_argument("--language", default="", help="Optional fixed language code (empty = auto)")
    args = parser.parse_args(argv)

    audio_path = Path(args.input)
    output_path = Path(args.output)
    if not audio_path.is_file():
        print(f"音频文件不存在: {audio_path}", file=sys.stderr)
        return 2

    srt, detected_lang, engine = transcribe_audio_to_srt(
        audio_path,
        model_override=args.model,
        language=args.language,
    )
    output_path.parent.mkdir(parents=True, exist_ok=True)
    tmp = output_path.with_suffix(output_path.suffix + ".tmp")
    tmp.write_text(srt, encoding="utf-8")
    os.replace(tmp, output_path)
    print(f"OK lang={detected_lang or 'unknown'} engine={engine} chars={len(srt)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
