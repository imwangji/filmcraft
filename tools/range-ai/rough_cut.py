"""AI Smart Rough-Cut planner (silence/breath + filler word detection) and
local broadcast-grade SFX synthesizer for FilmCraft MAJI TV (MAJI-47).
"""

from __future__ import annotations

import json
import re
import subprocess
import tempfile
from pathlib import Path
from typing import Any

import project_media_ingest
import proxies as proxies_mod
import storage as storage_mod


_SILENCE_START_RE = re.compile(r"silence_start:\s*([0-9.]+)")
_SILENCE_END_RE = re.compile(r"silence_end:\s*([0-9.]+)\s*\|\s*silence_duration:\s*([0-9.]+)")
_MEAN_VOL_RE = re.compile(r"mean_volume:\s*([-0-9.]+)\s*dB")
_FILLER_EXACT_RE = re.compile(
    r"^(?:嗯+|啊+|呃+|额+|哦+|那个+|就是说?|然后呢?|对吧|这个+|um+|uh+|erm+|hmm+|like|you know)[，。,.!！?？\s]*$",
    re.IGNORECASE,
)

SFX_PRESETS: dict[str, tuple[str, str]] = {
    "whoosh": (
        "MAJI_SFX_Whoosh.wav",
        "anoisesrc=d=0.55:c=pink:r=48000:a=0.35,"
        "bandpass=f=900:width_type=h:w=1100,"
        "afade=t=in:st=0:d=0.22:curve=qsin,"
        "afade=t=out:st=0.25:d=0.30:curve=qsin,"
        "volume=0.55",
    ),
    "pop": (
        "MAJI_SFX_Pop.wav",
        "aevalsrc='0.35*sin(2*PI*(620-340*t/0.16)*t)*exp(-22*t)':d=0.18:s=48000,"
        "afade=t=out:st=0.10:d=0.08",
    ),
    "chime": (
        "MAJI_SFX_Chime.wav",
        "aevalsrc='0.22*sin(2*PI*880*t)*exp(-5.5*t)+0.14*sin(2*PI*1320*t)*exp(-7.0*t)':d=0.65:s=48000,"
        "afade=t=in:st=0:d=0.015,afade=t=out:st=0.45:d=0.20",
    ),
    "riser": (
        "MAJI_SFX_Riser.wav",
        "anoisesrc=d=0.85:c=pink:r=48000:a=0.30,"
        "highpass=f=450,lowpass=f=2400,"
        "afade=t=in:st=0:d=0.72:curve=exp,"
        "afade=t=out:st=0.74:d=0.11",
    ),
}


def _probe_mean_volume_db(ffmpeg: str, file_path: Path, source_in_sec: float, duration_sec: float) -> float | None:
    sample_dur = min(max(5.0, duration_sec), 90.0)
    cmd = [
        ffmpeg,
        "-hide_banner",
        "-nostats",
        "-ss",
        f"{max(0.0, source_in_sec):.3f}",
        "-t",
        f"{sample_dur:.3f}",
        "-i",
        str(file_path),
        "-vn",
        "-af",
        "volumedetect",
        "-f",
        "null",
        "-",
    ]
    proc = subprocess.run(cmd, capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=30, check=False)
    m = _MEAN_VOL_RE.search(proc.stderr or "")
    return float(m.group(1)) if m else None


def _detect_silences_in_segment(
    ffmpeg: str,
    file_path: Path,
    *,
    source_in_sec: float,
    duration_sec: float,
    timeline_start_sec: float,
    min_silence_sec: float,
    pad_sec: float,
    noise_db: float,
) -> list[dict[str, Any]]:
    cmd = [
        ffmpeg,
        "-hide_banner",
        "-nostats",
        "-ss",
        f"{max(0.0, source_in_sec):.3f}",
        "-t",
        f"{max(0.1, duration_sec):.3f}",
        "-i",
        str(file_path),
        "-vn",
        "-af",
        f"silencedetect=noise={noise_db:.1f}dB:d={min_silence_sec:.2f}",
        "-f",
        "null",
        "-",
    ]
    proc = subprocess.run(
        cmd,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        timeout=90,
        check=False,
    )
    stderr = proc.stderr or ""
    regions: list[dict[str, Any]] = []
    cur_start: float | None = None
    for line in stderr.splitlines():
        m_start = _SILENCE_START_RE.search(line)
        if m_start:
            cur_start = float(m_start.group(1))
            continue
        m_end = _SILENCE_END_RE.search(line)
        if m_end:
            end_rel = float(m_end.group(1))
            dur_rel = float(m_end.group(2))
            start_rel = cur_start if cur_start is not None else max(0.0, end_rel - dur_rel)
            cur_start = None
            cut_s = timeline_start_sec + start_rel + pad_sec
            cut_e = timeline_start_sec + end_rel - pad_sec
            if cut_e - cut_s >= 0.35:
                regions.append(
                    {
                        "start_sec": round(cut_s, 3),
                        "end_sec": round(cut_e, 3),
                        "duration_sec": round(cut_e - cut_s, 3),
                        "timecode": project_media_ingest.format_cue_tc(cut_s),
                        "kind": "silence",
                        "label": f"长气口/静音 ({cut_e - cut_s:.1f}s)",
                        "text": "",
                        "enabled": True,
                    }
                )
    return regions


def _detect_filler_blocks(srt_text: str) -> list[dict[str, Any]]:
    if not (srt_text or "").strip():
        return []
    blocks = project_media_ingest.parse_subtitle_blocks(srt_text)
    regions: list[dict[str, Any]] = []
    for blk in blocks:
        text = str(blk.get("text") or "").strip()
        if not text or len(text) > 12:
            continue
        if not _FILLER_EXACT_RE.match(text):
            continue
        start = float(blk.get("start_sec") or 0.0)
        end = float(blk.get("end_sec") or start)
        if end - start < 0.18 or end - start > 3.5:
            continue
        regions.append(
            {
                "start_sec": round(start, 3),
                "end_sec": round(end, 3),
                "duration_sec": round(end - start, 3),
                "timecode": project_media_ingest.format_cue_tc(start),
                "kind": "filler",
                "label": f"口癖废话「{text}」",
                "text": text,
                "enabled": True,
            }
        )
    return regions


def _merge_regions(raw: list[dict[str, Any]]) -> list[dict[str, Any]]:
    if not raw:
        return []
    ordered = sorted(raw, key=lambda r: (r["start_sec"], r["end_sec"]))
    merged: list[dict[str, Any]] = []
    for item in ordered:
        if not merged or item["start_sec"] > merged[-1]["end_sec"] + 0.08:
            merged.append(dict(item))
        else:
            prev = merged[-1]
            prev["end_sec"] = round(max(prev["end_sec"], item["end_sec"]), 3)
            prev["duration_sec"] = round(prev["end_sec"] - prev["start_sec"], 3)
            if prev["kind"] != item["kind"]:
                prev["label"] = f"{prev['label']} + {item['label']}"
    for idx, r in enumerate(merged):
        r["id"] = f"rc-{idx}"
    return merged


def plan_rough_cut(
    store: storage_mod.Storage,
    *,
    segments: list[dict[str, Any]],
    srt: str = "",
    min_silence_sec: float = 0.75,
    pad_sec: float = 0.12,
    noise_db: float = -32.0,
) -> dict[str, Any]:
    """Scan dialogue segments + captions and return non-overlapping removable regions."""
    min_silence_sec = max(0.35, min(float(min_silence_sec or 0.75), 5.0))
    pad_sec = max(0.0, min(float(pad_sec or 0.12), 0.35))
    noise_db = max(-60.0, min(float(noise_db or -32.0), -12.0))

    raw_regions: list[dict[str, Any]] = []
    ffmpeg = proxies_mod.find_ffmpeg()
    if ffmpeg and segments:
        for seg in segments:
            if not isinstance(seg, dict):
                continue
            file_id = str(seg.get("file_id") or "").strip()
            if not file_id:
                continue
            try:
                fpath, _, _ = store.resolve_file(file_id)
            except Exception:
                continue
            src_in = float(seg.get("source_in_sec") or 0.0)
            dur = float(seg.get("duration_sec") or 0.0)
            tl_start = float(seg.get("timeline_start_sec") or 0.0)
            if dur <= 0.2:
                continue
            seg_regions = _detect_silences_in_segment(
                ffmpeg,
                fpath,
                source_in_sec=src_in,
                duration_sec=dur,
                timeline_start_sec=tl_start,
                min_silence_sec=min_silence_sec,
                pad_sec=pad_sec,
                noise_db=noise_db,
            )
            # Adaptive retry for talking-head recordings with room tone or soft BGM (where -32 dB finds 0 pauses)
            if not seg_regions and noise_db <= -30.0:
                mean_db = _probe_mean_volume_db(ffmpeg, fpath, src_in, dur)
                if mean_db is not None and mean_db > -28.0:
                    adaptive_db = max(-29.0, min(-18.0, mean_db - 3.0))
                    seg_regions = _detect_silences_in_segment(
                        ffmpeg,
                        fpath,
                        source_in_sec=src_in,
                        duration_sec=dur,
                        timeline_start_sec=tl_start,
                        min_silence_sec=min_silence_sec,
                        pad_sec=pad_sec,
                        noise_db=adaptive_db,
                    )
            raw_regions.extend(seg_regions)

    raw_regions.extend(_detect_filler_blocks(srt))
    merged = _merge_regions(raw_regions)
    total_saved = round(sum(float(r["duration_sec"]) for r in merged), 2)
    silence_count = sum(1 for r in merged if r["kind"] == "silence")
    filler_count = sum(1 for r in merged if r["kind"] == "filler")
    return {
        "ok": True,
        "cut_regions": merged,
        "count": len(merged),
        "silence_count": silence_count,
        "filler_count": filler_count,
        "total_saved_sec": total_saved,
    }


def _sfx_cache_path(store: storage_mod.Storage) -> Path:
    return store.projects_root / "_sfx_cache.json"


def _load_sfx_cache(store: storage_mod.Storage) -> dict[str, dict[str, Any]]:
    p = _sfx_cache_path(store)
    if not p.is_file():
        return {}
    try:
        data = json.loads(p.read_text(encoding="utf-8"))
        return data if isinstance(data, dict) else {}
    except Exception:
        return {}


def _save_sfx_cache(store: storage_mod.Storage, cache: dict[str, dict[str, Any]]) -> None:
    storage_mod._atomic_write_json(_sfx_cache_path(store), cache)


def generate_sfx_asset(store: storage_mod.Storage, *, preset: str = "whoosh") -> dict[str, Any]:
    """Synthesize (or reuse cached) broadcast-grade subtle SFX WAV in server Storage."""
    key = (preset or "whoosh").strip().lower()
    if key not in SFX_PRESETS:
        if any(k in key for k in ("pop", "ding", "点", "弹", "叮", "字")):
            key = "pop"
        elif any(k in key for k in ("chime", "bell", "金句", "钟", "提示")):
            key = "chime"
        elif any(k in key for k in ("rise", "swell", "推进", "升", "紧张")):
            key = "riser"
        else:
            key = "whoosh"

    cache = _load_sfx_cache(store)
    cached = cache.get(key)
    if isinstance(cached, dict) and cached.get("file_id"):
        try:
            store.resolve_file(str(cached["file_id"]))
            return {"ok": True, "cached": True, **cached}
        except Exception:
            pass

    ffmpeg = proxies_mod.find_ffmpeg()
    if not ffmpeg:
        raise RuntimeError("系统未找到 ffmpeg，无法生成本地提示音效。")

    filename, af_expr = SFX_PRESETS[key]
    with tempfile.TemporaryDirectory(prefix="fc_sfx_") as td:
        out_wav = Path(td) / filename
        cmd = [
            ffmpeg,
            "-y",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            af_expr,
            "-ac",
            "2",
            "-ar",
            "48000",
            "-c:a",
            "pcm_s16le",
            str(out_wav),
        ]
        proc = subprocess.run(cmd, capture_output=True, text=True, encoding="utf-8", errors="replace", timeout=20, check=False)
        if proc.returncode != 0 or not out_wav.is_file() or out_wav.stat().st_size < 100:
            raise RuntimeError(f"生成音效失败：{(proc.stderr or '').strip()[:200]}")
        rec = store.ingest_local_file(out_wav, filename)

    entry = {
        "preset": key,
        "file_id": rec["id"],
        "name": rec["name"],
        "virtual_path": rec.get("virtual_path") or rec["path"],
        "file_url": rec["url"],
        "bytes": int(rec["bytes"]),
    }
    cache[key] = entry
    _save_sfx_cache(store, cache)
    return {"ok": True, "cached": False, **entry}
