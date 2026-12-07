import base64
import bisect
import hashlib
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request
from pathlib import Path

import cv2
from scenedetect import ContentDetector, SceneManager, ThresholdDetector, open_video

from catalog import DATA, LOG, MODELS, RUNTIME, db, now, signature, source

THUMBS = DATA / "Thumbnails"
CLIPS = DATA / "Clips"
SUBTITLES = DATA / "Subtitles"
ASR_WORKER = Path(__file__).resolve().with_name("asr_worker.py")
LONG_SHOT_MAX_SECONDS = 18.0
SUB_SHOT_TARGET_SECONDS = 12.0
SUB_SHOT_MIN_SECONDS = 4.0
SENTENCE_ENDINGS = set("。！？.!?;；")
WINDOWLESS = getattr(subprocess, "CREATE_NO_WINDOW", 0)
HTTP = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def media(tool, args, timeout=120):
    command = [str(RUNTIME / f"{tool}.exe"), *map(str, args)]
    result = subprocess.run(command, capture_output=True, creationflags=WINDOWLESS, timeout=timeout)
    if result.returncode:
        message = result.stderr.decode("utf-8", errors="replace").strip()
        raise RuntimeError(message[-900:] or f"{tool} 退出码 {result.returncode}")
    return result.stdout


def metadata(path):
    result = json.loads(media("ffprobe", [
        "-v", "error", "-show_format", "-show_streams", "-of", "json", path,
    ]))
    videos = [item for item in result["streams"] if item["codec_type"] == "video"
              and not item.get("disposition", {}).get("attached_pic")]
    if not videos:
        raise ValueError("文件中没有可解码的视频轨")
    duration = 0.0
    for candidate in (videos[0].get("duration"), result.get("format", {}).get("duration")):
        try:
            duration = float(candidate)
        except (TypeError, ValueError):
            continue
        if 0 < duration < 14 * 86400:
            break
    if not 0 < duration < 14 * 86400:
        raise ValueError("视频时长无效")
    return duration, result["streams"]


TIMECODE = r"(\d{1,3}):(\d\d):(\d\d)[,.](\d{3})"
CUE = re.compile(rf"{TIMECODE}\s+-->\s+{TIMECODE}[^\n]*\n(.*?)(?=\n\s*\n|\Z)", re.S)


def parse_srt_cues(text):
    cues = []
    for match in CUE.finditer(text.replace("\r\n", "\n")):
        values = [int(value) for value in match.groups()[:8]]
        start, end = [
            h * 3600 + m * 60 + s + ms / 1000
            for h, m, s, ms in (values[:4], values[4:])
        ]
        words = " ".join(re.sub(r"<[^>]*>|\{[^}]*\}", "", match[9]).split())
        if end > start and words:
            cues.append((start, end, words))
    return sorted(cues)


def subtitle_cues(path, streams):
    files = [
        path.with_suffix(".zh.srt"),
        path.with_suffix(".zh-Hans.srt"),
        path.with_suffix(".zh-CN.srt"),
        path.with_suffix(".srt"),
        path.with_suffix(".vtt"),
        path.with_suffix(".en.srt"),
    ]
    text = ""
    for candidate in files:
        if candidate.is_file() and candidate.stat().st_size < 8_000_000:
            raw = candidate.read_bytes()
            for encoding in ("utf-8-sig", "gb18030", "utf-16"):
                try:
                    text = raw.decode(encoding)
                    break
                except UnicodeError:
                    pass
            if text:
                break
    if not text:
        formats = {"subrip", "ass", "ssa", "webvtt", "mov_text", "text"}
        subtitles = [item for item in streams if item["codec_type"] == "subtitle"
                     and item.get("codec_name") in formats]
        subtitles.sort(key=lambda item: item.get("tags", {}).get("language", "") not in {"zho", "chi", "cmn", "zh"})
        if subtitles:
            try:
                text = media("ffmpeg", [
                    "-v", "error", "-i", path, "-map", f"0:{subtitles[0]['index']}",
                    "-f", "srt", "pipe:1",
                ], timeout=240).decode("utf-8", errors="replace")
            except (RuntimeError, subprocess.TimeoutExpired):
                LOG.warning("无法读取 %s 的字幕轨", path.name)
    return parse_srt_cues(text)


_ASR_COMMAND_CACHE = None


def resolve_asr_command():
    """Find a Python command capable of importing faster_whisper."""
    global _ASR_COMMAND_CACHE
    if _ASR_COMMAND_CACHE is not None:
        return _ASR_COMMAND_CACHE or None

    candidates = []
    override = os.environ.get("FILM_LIBRARY_ASR_PYTHON", "").strip()
    if override:
        candidates.append([override])
    candidates.append([sys.executable])
    if os.name == "nt" and shutil.which("py"):
        candidates.append(["py", "-3"])
    if shutil.which("python"):
        candidates.append(["python"])
    if shutil.which("python3"):
        candidates.append(["python3"])

    for cmd in candidates:
        try:
            probe = subprocess.run(
                [*cmd, "-c", "import faster_whisper"],
                capture_output=True,
                creationflags=WINDOWLESS,
                timeout=15,
            )
            if probe.returncode == 0:
                _ASR_COMMAND_CACHE = cmd
                return cmd
        except (OSError, subprocess.TimeoutExpired):
            continue

    _ASR_COMMAND_CACHE = []
    return None


def is_non_chinese_dialogue(text):
    """Detect dialogue that is primarily non-Chinese (e.g. English interviews/talks)."""
    if not text:
        return False
    ascii_letters = sum(1 for ch in text if ("a" <= ch <= "z") or ("A" <= ch <= "Z"))
    cjk_chars = sum(1 for ch in text if "\u3400" <= ch <= "\u9fff")
    return ascii_letters >= 12 and cjk_chars < max(4, int(ascii_letters * 0.15))


def subdivide_long_shot(
    start,
    end,
    cues,
    max_sec=LONG_SHOT_MAX_SECONDS,
    target_sec=SUB_SHOT_TARGET_SECONDS,
    min_sec=SUB_SHOT_MIN_SECONDS,
):
    """Split a long fixed-camera dialogue shot along natural subtitle boundaries.

    Short shots (`<= max_sec`) and silent/non-dialogue visual shots remain untouched so
    normal cinematic shots are unaffected while long interviews/speeches become crisp
    ~10-16 second sentence-aligned searchable segments.
    """
    duration = end - start
    if duration <= max_sec:
        return [(start, end)]

    shot_cues = [
        (max(start, c_start), min(end, c_end), words)
        for c_start, c_end, words in cues
        if c_end > start + 0.05 and c_start < end - 0.05 and words.strip()
    ]
    speech_chars = sum(len(words) for _, _, words in shot_cues)
    if len(shot_cues) < 2 and speech_chars < 30:
        return [(start, end)]

    candidates = []
    for index, (_, c_end, words) in enumerate(shot_cues):
        next_start = max(shot_cues[index + 1][0], c_end) if index + 1 < len(shot_cues) else end
        gap = max(0.0, next_start - c_end)
        cut_t = min(next_start, c_end + min(gap / 2.0, 0.35))
        if start + min_sec <= cut_t <= end - min_sec:
            sentence_end = words[-1] in SENTENCE_ENDINGS
            pause = gap >= 0.45
            bonus = 3.0 if (sentence_end and pause) else (2.0 if sentence_end else (1.5 if pause else 0.0))
            candidates.append((round(cut_t, 4), bonus))

    cuts = [start]
    cursor = start
    while end - cursor > max_sec:
        upper = min(cursor + max_sec, end - min_sec)
        lower = cursor + min_sec
        if upper < lower:
            break
        in_window = [(t, bonus) for t, bonus in candidates if lower <= t <= upper]
        if in_window:
            chosen = min(in_window, key=lambda item: abs((item[0] - cursor) - target_sec) - item[1])[0]
        else:
            remaining = end - cursor
            pieces = max(2, int((remaining + target_sec - 0.01) // target_sec))
            step = max(min_sec, min(max_sec, remaining / pieces))
            chosen = round(min(upper, cursor + step), 4)
        if chosen <= cursor + 0.29:
            break
        cuts.append(chosen)
        cursor = chosen
    cuts.append(end)
    return [(a, b) for a, b in zip(cuts, cuts[1:]) if b - a >= 0.29]


class Frames:
    def __init__(self, path):
        self.path = path
        self.capture = cv2.VideoCapture(str(path), cv2.CAP_FFMPEG)
        if not self.capture.isOpened():
            self.capture.release()
            raise RuntimeError("无法打开影片画面")

    def close(self):
        self.capture.release()

    def at(self, timecode):
        self.capture.set(cv2.CAP_PROP_POS_MSEC, timecode * 1000)
        ok, frame = self.capture.read()
        if not ok:
            return media("ffmpeg", [
                "-v", "error", "-ss", f"{timecode:.4f}", "-i", self.path, "-frames:v", "1",
                "-vf", "scale=640:640:force_original_aspect_ratio=decrease",
                "-f", "image2pipe", "-vcodec", "mjpeg", "pipe:1",
            ])
        height, width = frame.shape[:2]
        if max(width, height) > 640:
            factor = 640 / max(width, height)
            frame = cv2.resize(frame, (round(width * factor), round(height * factor)), interpolation=cv2.INTER_AREA)
        ok, jpg = cv2.imencode(".jpg", frame, [cv2.IMWRITE_JPEG_QUALITY, 84])
        if not ok:
            raise RuntimeError("无法生成镜头关键帧")
        return jpg.tobytes()

    def shot(self, start, end):
        duration = end - start
        fractions = (0.5,) if duration < 1.25 else (0.22, 0.5, 0.78)
        frames = [self.at(start + duration * fraction) for fraction in fractions]
        return frames, frames[len(frames) // 2]


class Vision:
    def __init__(self):
        self.process = None
        self.address = None

    def start(self, stop):
        if stop.is_set():
            raise Changed()
        if self.process and self.process.poll() is None:
            return
        runtime = RUNTIME / "Llama"
        model = MODELS / "Qwen3VL-4B-Instruct-Q4_K_M.gguf"
        projector = MODELS / "mmproj-Qwen3VL-4B-Instruct-Q8_0.gguf"
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            port = sock.getsockname()[1]
        self.address = f"http://127.0.0.1:{port}"
        with (DATA / "model.log").open("wb") as log:
            self.process = subprocess.Popen([
                str(runtime / "llama-server.exe"), "-m", str(model), "--mmproj", str(projector),
                "--host", "127.0.0.1", "--port", str(port), "-ngl", "99", "-c", "4096",
                "-np", "1", "--no-webui", "--image-max-tokens", "192",
            ], cwd=runtime, stdout=log, stderr=log, creationflags=WINDOWLESS)
        deadline = time.monotonic() + 100
        while not stop.wait(0.5) and time.monotonic() < deadline:
            if self.process.poll() is not None:
                break
            try:
                with HTTP.open(self.address + "/health", timeout=2) as response:
                    if response.status == 200:
                        return
            except OSError:
                pass
        self.close()
        raise RuntimeError("视觉模型未能启动。诊断详情见 Data/model.log")

    def close(self):
        if self.process and self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(5)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait()
        self.process = None

    def describe(self, frames, stop):
        self.start(stop)
        prompt = (
            "你在给电影镜头建剪辑素材索引。这些是同一镜头按时间排序的画面。"
            "用简体中文描述可见的人物或动物、环境、显著物件、动作和构图。"
            "动作无法从画面确认时用静态描述。根据可见线索给出适合检索的标签，"
            "优先具体物件、地点、动作、景别、光线和氛围。"
            "只输出一行 JSON，格式为"
            '{"caption":"40到90字的具体画面描述","tags":["3到8个简短的标签"]}。'
        )
        content = [{"type": "text", "text": prompt}]
        for frame in frames:
            if not frame:
                continue
            url = "data:image/jpeg;base64," + base64.b64encode(frame).decode("ascii")
            content.append({"type": "image_url", "image_url": {"url": url}})
        payload = {
            "messages": [{"role": "user", "content": content}], "temperature": 0.1, "max_tokens": 225,
            "response_format": {"type": "json_object"},
        }
        request = urllib.request.Request(
            self.address + "/v1/chat/completions", json.dumps(payload).encode("utf-8"),
            {"Content-Type": "application/json"},
        )
        with HTTP.open(request, timeout=110) as response:
            text = json.load(response)["choices"][0]["message"]["content"].strip()
        match = re.search(r"\{.*\}", text, flags=re.S)
        result = json.loads(match[0] if match else text)
        caption = result.get("caption")
        tags = result.get("tags")
        if not isinstance(caption, str) or not caption.strip() or not isinstance(tags, list):
            raise ValueError("视觉模型返回了无效描述")
        return caption.strip()[:380], "、".join(tag.strip()[:35] for tag in tags[:10] if isinstance(tag, str))

    def translate_dialogue(self, dialogue, stop):
        """Translate non-Chinese interview/speech dialogue into concise Simplified Chinese."""
        self.start(stop)
        prompt = (
            "请将下面这段视频访谈或对白准确翻译为简明的简体中文，"
            "保留关键专有名词和英文缩写（如 AI、GPU、公司或人名），"
            "只输出中文译文，不要添加任何解释或引号：\n" + dialogue[:500]
        )
        payload = {
            "messages": [{"role": "user", "content": prompt}],
            "temperature": 0.1,
            "max_tokens": 220,
        }
        request = urllib.request.Request(
            self.address + "/v1/chat/completions",
            json.dumps(payload).encode("utf-8"),
            {"Content-Type": "application/json"},
        )
        with HTTP.open(request, timeout=45) as response:
            text = json.load(response)["choices"][0]["message"]["content"].strip()
        text = " ".join(text.strip('"\'“”').split())
        return text[:420]


class Changed(Exception):
    pass


class Analyzer:
    def __init__(self, embeddings, stop, wake):
        self.embeddings = embeddings
        self.stop = stop
        self.wake = wake
        self.vision = Vision()
        THUMBS.mkdir(parents=True, exist_ok=True)

    def claim(self):
        with db() as sql:
            sql.execute("BEGIN IMMEDIATE")
            film = sql.execute("""
                SELECT * FROM films WHERE status='queued' AND retry_at <= ? ORDER BY added,path LIMIT 1
            """, (now(),)).fetchone()
            if film:
                sql.execute("""
                    UPDATE films SET status='working', phase='识别切点', error=NULL, updated=? WHERE id=?
                """, (now(), film["id"]))
        return film

    def check(self, film, path, sql=None):
        if self.stop.is_set():
            raise Changed()
        try:
            if signature(path) != film["fingerprint"]:
                raise Changed()
        except OSError as exc:
            raise Changed() from exc
        if sql:
            row = sql.execute("SELECT path,fingerprint,status FROM films WHERE id=?", (film["id"],)).fetchone()
            if not row or row["path"] != film["path"] or row["fingerprint"] != film["fingerprint"] or row["status"] != "working":
                raise Changed()

    def resolve_subtitles(self, film, path, streams):
        """Load subtitles in priority order: sidecar -> embedded -> cached ASR -> live GPU ASR."""
        cues = subtitle_cues(path, streams)
        if cues:
            return cues
        if os.environ.get("FILM_LIBRARY_DISABLE_ASR", "").strip() in {"1", "true", "yes"}:
            return []
        has_audio = any(item.get("codec_type") == "audio" for item in streams)
        if not has_audio:
            return []

        SUBTITLES.mkdir(parents=True, exist_ok=True)
        edition = hashlib.sha256(film["fingerprint"].encode()).hexdigest()[:12]
        cache_srt = SUBTITLES / f"{film['id']}-{edition}.srt"
        if cache_srt.is_file():
            return parse_srt_cues(cache_srt.read_text(encoding="utf-8", errors="replace"))

        asr_cmd = resolve_asr_command()
        if not asr_cmd or not ASR_WORKER.is_file():
            LOG.info("未检测到 faster-whisper 环境，跳过 %s 的自动语音转写", film["title"])
            return []

        # Release GPU VRAM from llama-server before running faster-whisper on CUDA.
        self.vision.close()
        with db() as sql:
            self.check(film, path, sql)
            sql.execute("UPDATE films SET phase='语音转写字幕', updated=? WHERE id=?", (now(), film["id"]))

        LOG.info("未找到字幕，开始语音转写 %s", film["title"])
        try:
            with tempfile.TemporaryDirectory(prefix="filmlib-asr-") as tmpdir:
                wav_path = Path(tmpdir) / "audio.wav"
                media("ffmpeg", [
                    "-nostdin", "-y", "-v", "error", "-i", path,
                    "-vn", "-ac", "1", "-ar", "16000", "-c:a", "pcm_s16le", wav_path,
                ], timeout=900)
                self.check(film, path)
                run = subprocess.run(
                    [*asr_cmd, "-B", str(ASR_WORKER), "--input", str(wav_path), "--output", str(cache_srt)],
                    capture_output=True,
                    creationflags=WINDOWLESS,
                    timeout=1800,
                )
                if run.returncode != 0:
                    stderr = run.stderr.decode("utf-8", errors="replace").strip()[-400:]
                    LOG.warning("语音转写 %s 失败（降级为纯画面索引）: %s", film["title"], stderr)
                    return []
                stdout = run.stdout.decode("utf-8", errors="replace").strip()
                LOG.info("语音转写完成 %s (%s)", film["title"], stdout)
                if cache_srt.is_file():
                    return parse_srt_cues(cache_srt.read_text(encoding="utf-8", errors="replace"))
        except Changed:
            raise
        except Exception as exc:
            LOG.warning("语音转写 %s 异常（降级为纯画面索引）: %s", film["title"], exc)
        return []

    def boundaries(self, film, path, duration, cues=()):
        manager = SceneManager()
        manager.add_detector(ContentDetector(threshold=21, min_scene_len=0.30))
        manager.add_detector(ThresholdDetector(threshold=12, min_scene_len=0.30, add_final_scene=True))
        manager.detect_scenes(open_video(str(path)))
        cuts = [0.0]
        for begin, _ in manager.get_scene_list(start_in_scene=True):
            stamp = round(begin.seconds, 4)
            if cuts[-1] + 0.29 < stamp < duration - 0.29:
                cuts.append(stamp)
        cuts.append(duration)
        segments = []
        for start, end in zip(cuts, cuts[1:]):
            segments.extend(subdivide_long_shot(start, end, cues))
        edition = hashlib.sha256(film["fingerprint"].encode()).hexdigest()[:12]
        rows = [
            (f"{film['id']}-{edition}-{index:05d}", film["id"], index, start, end)
            for index, (start, end) in enumerate(segments, 1)
        ]
        with db() as sql:
            sql.execute("BEGIN IMMEDIATE")
            self.check(film, path, sql)
            sql.executemany("INSERT INTO shots(id,film_id,ordinal,start,end) VALUES(?,?,?,?,?)", rows)
            sql.execute("UPDATE films SET duration=?, total=?, updated=? WHERE id=?",
                        (duration, len(rows), now(), film["id"]))

    def analyze(self, film):
        path = source(film["path"])
        self.check(film, path)
        duration, streams = metadata(path)
        cues = self.resolve_subtitles(film, path, streams)
        if not film["total"]:
            with db() as sql:
                self.check(film, path, sql)
                sql.execute("UPDATE films SET phase='识别切点', updated=? WHERE id=?", (now(), film["id"]))
            self.boundaries(film, path, duration, cues)
        starts = [cue[0] for cue in cues]
        ends = []
        for _, end, _ in cues:
            ends.append(max(end, ends[-1] if ends else 0))
        with db() as sql:
            self.check(film, path, sql)
            sql.execute("UPDATE films SET phase='理解镜头画面', updated=? WHERE id=?", (now(), film["id"]))
            shots = sql.execute("""
                SELECT * FROM shots WHERE film_id=? AND caption IS NULL ORDER BY ordinal
            """, (film["id"],)).fetchall()
        frames = Frames(path)
        try:
            for shot in shots:
                self.check(film, path)
                pictures, thumb = frames.shot(shot["start"], shot["end"])
                if not thumb:
                    raise RuntimeError(f"镜头 {shot['ordinal']} 没有解码出画面")
                try:
                    caption, tags = self.vision.describe(pictures, self.stop)
                except (ValueError, json.JSONDecodeError):
                    caption, tags = self.vision.describe([thumb], self.stop)
                left = bisect.bisect_right(ends, shot["start"])
                right = bisect.bisect_left(starts, shot["end"])
                raw_dialogue = " ".join(words for _, end, words in cues[left:right] if end > shot["start"])[:600]
                dialogue = raw_dialogue
                if raw_dialogue and is_non_chinese_dialogue(raw_dialogue):
                    try:
                        zh = self.vision.translate_dialogue(raw_dialogue, self.stop)
                        if zh:
                            dialogue = f"{zh} | {raw_dialogue}"[:900]
                    except Changed:
                        raise
                    except Exception:
                        LOG.debug("英文对白翻译跳过（保留原文）", exc_info=True)
                embed_parts = [caption, tags]
                if dialogue:
                    embed_parts.append("台词：" + dialogue)
                vector = self.embeddings.encode("。".join(part for part in embed_parts if part))
                image = THUMBS / (shot["id"] + ".jpg")
                temporary = image.with_suffix(".tmp")
                temporary.write_bytes(thumb)
                os.replace(temporary, image)
                with db() as sql:
                    sql.execute("BEGIN IMMEDIATE")
                    self.check(film, path, sql)
                    sql.execute("UPDATE shots SET caption=?,tags=?,dialogue=?,vector=? WHERE id=?",
                                (caption, tags, dialogue, vector.tobytes(), shot["id"]))
                    sql.execute("UPDATE films SET done=done+1,updated=? WHERE id=?", (now(), film["id"]))
        finally:
            frames.close()
        with db() as sql:
            sql.execute("BEGIN IMMEDIATE")
            self.check(film, path, sql)
            sql.execute("""
                UPDATE films SET status='ready',phase='已入库',error=NULL,attempts=0,updated=?
                WHERE id=? AND done=total AND total>0
            """, (now(), film["id"]))
        LOG.info("入库完成 %s", film["title"])

    def run(self):
        try:
            while not self.stop.is_set():
                film = self.claim()
                if not film:
                    if not self.wake.wait(20):
                        self.vision.close()
                    self.wake.clear()
                    continue
                LOG.info("开始分析 %s", film["title"])
                try:
                    self.analyze(film)
                except Changed:
                    if self.stop.is_set():
                        break
                    with db() as sql:
                        sql.execute("""
                            UPDATE films SET status='queued',phase='等待文件稳定',retry_at=?,updated=?
                            WHERE id=? AND path=? AND fingerprint=? AND status='working'
                        """, (now() + 15, now(), film["id"], film["path"], film["fingerprint"]))
                except Exception as error:
                    if self.stop.is_set():
                        break
                    LOG.exception("分析失败 %s", film["title"])
                    attempts = film["attempts"] + 1
                    with db() as sql:
                        sql.execute("""
                            UPDATE films SET status=?,phase=?,attempts=?,error=?,retry_at=?,updated=?
                            WHERE id=? AND path=? AND fingerprint=? AND status='working'
                        """, ("failed" if attempts >= 3 else "queued", "分析失败" if attempts >= 3 else "等待重试",
                              attempts, str(error)[:420], now() + 20 * attempts, now(),
                              film["id"], film["path"], film["fingerprint"]))
        finally:
            self.vision.close()


_clip_locks = [threading.Lock() for _ in range(16)]
_clip_slots = threading.BoundedSemaphore(2)
_cleanup_lock = threading.Lock()
_last_cleanup = 0


def maintain_clip_cache():
    global _last_cleanup
    with _cleanup_lock:
        if time.monotonic() - _last_cleanup < 90:
            return
        _last_cleanup = time.monotonic()
        files = []
        for candidate in CLIPS.glob("*.mp4"):
            if not candidate.name.endswith(".tmp.mp4"):
                try:
                    stat = candidate.stat()
                    files.append((stat.st_mtime, stat.st_size, candidate))
                except OSError:
                    pass
        size = sum(item[1] for item in files)
        for modified, length, path in sorted(files):
            if size <= 2 * 1024**3 or modified > time.time() - 600:
                break
            try:
                path.unlink()
                size -= length
            except OSError:
                pass


def render_clip(row, start, end, quality):
    CLIPS.mkdir(parents=True, exist_ok=True)
    maintain_clip_cache()
    stamp = row["fingerprint"].replace(":", "-")
    key = f"{row['id']}-{stamp}-{start:.3f}-{end:.3f}-{quality}.mp4"
    target = CLIPS / key
    lock = _clip_locks[hash(key) % len(_clip_locks)]
    with lock:
        if target.is_file():
            os.utime(target)
            return target
        temporary = target.with_suffix(".tmp.mp4")
        options = ["-vf", "scale=-2:min(720\\,ih),setsar=1"] if quality == "preview" else [
            "-vf", "pad=ceil(iw/2)*2:ceil(ih/2)*2"
        ]
        with _clip_slots:
            try:
                media("ffmpeg", [
                    "-nostdin", "-y", "-v", "error", "-ss", f"{start:.4f}", "-i", source(row["path"]),
                    "-t", f"{end-start:.4f}", "-map", "0:V:0", "-map", "0:a:0?", *options,
                    "-c:v", "libx264", "-preset", "veryfast", "-crf", "21" if quality == "preview" else "17",
                    "-pix_fmt", "yuv420p", "-threads", "3", "-c:a", "aac", "-b:a", "160k",
                    "-movflags", "+faststart", temporary,
                ], timeout=90)
                os.replace(temporary, target)
            finally:
                temporary.unlink(missing_ok=True)
        return target
