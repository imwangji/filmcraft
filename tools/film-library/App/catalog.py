import contextlib
import heapq
import json
import logging
import os
import re
import sqlite3
import threading
import time
import uuid
from collections import defaultdict
from pathlib import Path

import numpy as np

VIDEO_TYPES = {".mp4", ".mkv", ".mov", ".avi", ".m4v", ".webm", ".ts", ".m2ts", ".wmv", ".mpg", ".mpeg"}
ROOT = Path(os.getenv("FILM_LIBRARY_HOME", Path(__file__).resolve().parent.parent)).resolve()
DATA = ROOT / "Data"
FILMS = ROOT / "Films"
RUNTIME = ROOT / "Runtime"
MODELS = RUNTIME / "Models"
CONFIG = DATA / "settings.json"
LOG = logging.getLogger("film-library")


def now():
    return int(time.time())


def signature(path):
    return analysis_stamp(path.stat())


def analysis_stamp(stat):
    return f"{stat.st_size}:{stat.st_mtime_ns}:2"


def file_key(stat):
    if stat.st_ino:
        return f"{stat.st_dev}:{stat.st_ino}:{getattr(stat, 'st_birthtime_ns', 0)}"
    return None


def source(relative):
    root = FILMS.resolve()
    path = (root / relative).resolve()
    if not path.is_relative_to(root):
        raise ValueError("片源路径不在影片文件夹内")
    return path


def settings():
    DATA.mkdir(parents=True, exist_ok=True)
    if not CONFIG.exists():
        from secrets import token_urlsafe

        with CONFIG.open("x", encoding="utf-8") as file:
            json.dump({"port": 8765, "listen": "0.0.0.0", "api_key": token_urlsafe(32)}, file, indent=2)
    config = json.loads(CONFIG.read_text(encoding="utf-8-sig"))
    if len(config["api_key"]) < 24:
        raise ValueError("API key 太短")
    return config


@contextlib.contextmanager
def db():
    connection = sqlite3.connect(DATA / "library.sqlite3", timeout=15)
    connection.row_factory = sqlite3.Row
    connection.execute("PRAGMA foreign_keys = ON")
    try:
        with connection:
            yield connection
    finally:
        connection.close()


def initialize():
    DATA.mkdir(parents=True, exist_ok=True)
    FILMS.mkdir(parents=True, exist_ok=True)
    with db() as sql:
        sql.execute("PRAGMA journal_mode = WAL")
        sql.executescript("""
            CREATE TABLE IF NOT EXISTS films (
                id TEXT PRIMARY KEY, path TEXT NOT NULL UNIQUE, title TEXT NOT NULL,
                fingerprint TEXT NOT NULL, status TEXT NOT NULL, phase TEXT NOT NULL DEFAULT '',
                duration REAL, done INTEGER NOT NULL DEFAULT 0, total INTEGER NOT NULL DEFAULT 0,
                error TEXT, attempts INTEGER NOT NULL DEFAULT 0, retry_at INTEGER NOT NULL DEFAULT 0,
                added INTEGER NOT NULL, updated INTEGER NOT NULL, file_key TEXT
            );
            CREATE TABLE IF NOT EXISTS shots (
                id TEXT PRIMARY KEY, film_id TEXT NOT NULL REFERENCES films(id) ON DELETE CASCADE,
                ordinal INTEGER NOT NULL, start REAL NOT NULL, end REAL NOT NULL,
                caption TEXT, tags TEXT, dialogue TEXT NOT NULL DEFAULT '', vector BLOB
            );
            CREATE INDEX IF NOT EXISTS shots_film ON shots(film_id, ordinal);
            CREATE INDEX IF NOT EXISTS films_queue ON films(status, retry_at, added);
        """)
        if "file_key" not in {row["name"] for row in sql.execute("PRAGMA table_info(films)")}:
            sql.execute("ALTER TABLE films ADD COLUMN file_key TEXT")
        sql.execute("UPDATE films SET status='queued', phase='等待继续', retry_at=0 WHERE status='working'")


def readable(path):
    if os.name != "nt":
        return True
    import ctypes
    from ctypes import wintypes

    api = ctypes.WinDLL("kernel32", use_last_error=True)
    open_file = api.CreateFileW
    open_file.argtypes = [
        wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD, wintypes.LPVOID,
        wintypes.DWORD, wintypes.DWORD, wintypes.HANDLE,
    ]
    open_file.restype = wintypes.HANDLE
    close_file = api.CloseHandle
    close_file.argtypes = [wintypes.HANDLE]
    handle = open_file(str(path), 0x80000000, 1, None, 3, 0x80, None)
    if handle == ctypes.c_void_p(-1).value:
        return False
    close_file(handle)
    return True


class Inbox:
    def __init__(self, stop, wake, settle_seconds=8):
        self.stop = stop
        self.wake = wake
        self.settle_seconds = settle_seconds
        self.pending = {}

    def scan(self):
        if not FILMS.is_dir():
            return
        with db() as sql:
            known = {row["path"]: row for row in sql.execute("SELECT * FROM films")}
        observed = {}
        scan_errors = []
        for folder, dirs, names in os.walk(FILMS, onerror=scan_errors.append):
            dirs[:] = [name for name in dirs if not name.startswith(".")]
            for name in names:
                candidate = Path(folder) / name
                if name.startswith(".") or candidate.suffix.lower() not in VIDEO_TYPES:
                    continue
                relative = candidate.relative_to(FILMS).as_posix()
                observed[relative] = None
                try:
                    stat = source(relative).stat()
                    observed[relative] = (analysis_stamp(stat), file_key(stat))
                except (OSError, ValueError):
                    continue

        if not scan_errors and self.relocate(known, observed):
            with db() as sql:
                known = {row["path"]: row for row in sql.execute("SELECT * FROM films")}

        backfill = []
        for relative, current in observed.items():
            if current is None:
                continue
            stamp, key = current
            old = known.get(relative)
            if old and old["fingerprint"] == stamp and old["status"] != "missing":
                self.pending.pop(relative, None)
                if key and old["file_key"] != key:
                    backfill.append((key, old["id"]))
                continue
            previous, since = self.pending.get(relative, (None, 0))
            if previous != current:
                self.pending[relative] = (current, time.monotonic())
                continue
            if time.monotonic() - since < self.settle_seconds or not readable(source(relative)):
                continue
            self.queue(relative, stamp, key)
            self.pending.pop(relative, None)
        if backfill:
            with db() as sql:
                sql.executemany("UPDATE films SET file_key=? WHERE id=?", backfill)
        if not scan_errors:
            missing = [
                (now(), row["id"]) for relative, row in known.items()
                if relative not in observed and row["status"] != "missing"
            ]
            if missing:
                with db() as sql:
                    sql.executemany("UPDATE films SET status='missing', updated=? WHERE id=?", missing)
        self.pending = {path: item for path, item in self.pending.items() if path in observed}

    def relocate(self, known, observed):
        indexed = defaultdict(list)
        for row in known.values():
            if row["file_key"]:
                indexed[(row["fingerprint"], row["file_key"])].append(row)

        paths = defaultdict(list)
        for relative, current in observed.items():
            if current and current[1]:
                paths[current].append(relative)

        moves = {}
        for current, destinations in paths.items():
            candidates = indexed.get(current, [])
            if len(destinations) != 1 or len(candidates) != 1:
                continue
            relative, prior = destinations[0], candidates[0]
            old_path = prior["path"]
            if old_path in observed and observed[old_path] in (None, current):
                continue
            moves[relative] = prior

        if not moves:
            return False
        timestamp = now()
        displaced = {row["id"] for row in moves.values()}
        displaced.update(known[relative]["id"] for relative in moves if relative in known)
        with db() as sql:
            sql.execute("BEGIN IMMEDIATE")
            # Park the rows first so a swap or an occupied destination cannot violate UNIQUE(path).
            sql.executemany("UPDATE films SET path=?, status='missing', updated=? WHERE id=?", [
                (f".missing/{film_id}", timestamp, film_id) for film_id in displaced
            ])
            sql.executemany("""
                UPDATE films SET path=?, title=?,
                status=CASE WHEN total>0 AND done=total THEN 'ready' ELSE 'queued' END,
                phase=CASE WHEN total>0 AND done=total THEN '已入库' ELSE '等待继续' END,
                error=NULL, attempts=0, retry_at=0, updated=? WHERE id=?
            """, [
                (relative, Path(relative).stem, timestamp, prior["id"])
                for relative, prior in moves.items()
            ])
        self.wake.set()
        return True

    def queue(self, relative, stamp, key):
        title = Path(relative).stem
        timestamp = now()
        with db() as sql:
            prior = sql.execute("SELECT * FROM films WHERE path=?", (relative,)).fetchone()
            if prior and prior["fingerprint"] == stamp:
                complete = prior["total"] and prior["done"] == prior["total"]
                sql.execute(
                    "UPDATE films SET status=?, phase=?, file_key=?, updated=?, error=NULL, retry_at=0, attempts=0 WHERE id=?",
                    ("ready" if complete else "queued", "已入库" if complete else "等待分析",
                     key, timestamp, prior["id"]),
                )
            elif prior:
                sql.execute("DELETE FROM shots WHERE film_id=?", (prior["id"],))
                sql.execute("""
                    UPDATE films SET fingerprint=?, file_key=?, status='queued', phase='等待分析', duration=NULL,
                    done=0, total=0, error=NULL, attempts=0, retry_at=0, updated=? WHERE id=?
                """, (stamp, key, timestamp, prior["id"]))
            else:
                sql.execute("""
                    INSERT INTO films(id,path,title,fingerprint,file_key,status,phase,added,updated)
                    VALUES(?,?,?,?,?,'queued','等待分析',?,?)
                """, (uuid.uuid4().hex[:24], relative, title, stamp, key, timestamp, timestamp))
        self.wake.set()

    def run(self):
        while not self.stop.is_set():
            try:
                self.scan()
            except Exception:
                LOG.exception("影片目录扫描失败")
            self.stop.wait(3)


class Embeddings:
    def __init__(self):
        self.lock = threading.Lock()
        self.session = None

    def load(self):
        import onnxruntime as ort
        from tokenizers import Tokenizer

        options = ort.SessionOptions()
        options.intra_op_num_threads = 2
        self.tokenizer = Tokenizer.from_file(str(MODELS / "bge-tokenizer.json"))
        self.tokenizer.enable_truncation(max_length=512)
        self.session = ort.InferenceSession(
            str(MODELS / "bge.onnx"), sess_options=options, providers=["CPUExecutionProvider"]
        )

    def encode(self, value, query=False):
        with self.lock:
            if self.session is None:
                self.load()
            if query:
                value = "为这个句子生成表示以用于检索相关文章：" + value
            tokens = self.tokenizer.encode(value)
            arrays = {
                "input_ids": tokens.ids,
                "attention_mask": tokens.attention_mask,
                "token_type_ids": tokens.type_ids,
            }
            inputs = {item.name: np.array([arrays[item.name]], dtype=np.int64) for item in self.session.get_inputs()}
            output = self.session.run(None, inputs)[0]
        vector = output[0, 0] if output.ndim == 3 else output[0]
        return np.asarray(vector / max(np.linalg.norm(vector), 1e-12), dtype="<f4")


def terms(value):
    parts = re.findall(r"[\u3400-\u9fff]+|[a-z0-9]+", value.casefold())
    tokens = set()
    for part in parts:
        if "\u3400" <= part[0] <= "\u9fff" and len(part) > 1:
            tokens.update(part[index:index + 2] for index in range(len(part) - 1))
        else:
            tokens.add(part)
    return tokens


SHOT_COLUMNS = """
    SELECT s.*, f.title, f.path, f.fingerprint, f.duration AS film_duration
    FROM shots s JOIN films f ON f.id=s.film_id WHERE f.status='ready' AND s.caption IS NOT NULL
"""


def is_current(row):
    try:
        return signature(source(row["path"])) == row["fingerprint"]
    except (OSError, ValueError):
        return False


def find_shot(shot_id):
    with db() as sql:
        row = sql.execute(SHOT_COLUMNS + " AND s.id=?", (shot_id,)).fetchone()
    return row if row and is_current(row) else None


def search(embeddings, query, film="", limit=12, min_seconds=0, max_seconds=0, exclude=(), allowed=None):
    q = query.strip()
    query_terms = terms(q)
    embedding = None
    conditions = []
    args = []
    if not any(word in q for word in ("全黑", "纯黑", "黑屏", "黑场", "黑画面")):
        conditions.append("instr(s.tags, '全黑')=0 AND instr(s.tags, '纯黑')=0 AND instr(s.tags, '黑屏')=0")
    if film:
        conditions.append("(f.id=? OR instr(lower(f.title), lower(?)) > 0)")
        args.extend([film, film])
    if min_seconds:
        conditions.append("s.end - s.start >= ?")
        args.append(min_seconds)
    if max_seconds:
        conditions.append("s.end - s.start <= ?")
        args.append(max_seconds)
    statement = SHOT_COLUMNS + "".join(" AND " + item for item in conditions)
    if not q:
        statement += " ORDER BY f.added DESC, s.ordinal"
    heap = []
    checked = {}
    exclusions = set(exclude)
    with db() as sql:
        cursor = sql.execute(statement, args)
        while batch := cursor.fetchmany(384):
            if allowed is not None:
                batch = [row for row in batch if row["id"] in allowed]
                if not batch:
                    continue
            if q:
                if embedding is None:
                    embedding = embeddings.encode(q, query=True)
                matrix = np.stack([np.frombuffer(row["vector"], dtype="<f4") for row in batch])
                similarities = matrix @ embedding
            else:
                similarities = [0.0] * len(batch)
            for row, similarity in zip(batch, similarities):
                if row["id"] in exclusions:
                    continue
                film_id = row["film_id"]
                if film_id not in checked:
                    checked[film_id] = is_current(row)
                if not checked[film_id]:
                    continue
                if not q:
                    heap.append((0.0, row["id"], row))
                    if len(heap) == limit:
                        return [(item[2], None) for item in heap]
                    continue
                dialogue_text = row["dialogue"] or ""
                caption = " ".join((row["caption"], row["tags"], dialogue_text, row["title"]))
                overlap = len(query_terms & terms(caption)) / max(1, len(query_terms))
                exact = q.casefold() in caption.casefold()
                dialogue_bonus = 0.0
                if dialogue_text:
                    dialogue_overlap = len(query_terms & terms(dialogue_text)) / max(1, len(query_terms))
                    dialogue_exact = q.casefold() in dialogue_text.casefold()
                    dialogue_bonus = 0.08 * dialogue_overlap + 0.08 * dialogue_exact
                score = 0.78 * float(similarity) + 0.22 * overlap + 0.12 * exact + dialogue_bonus
                item = (score, row["id"], row)
                if len(heap) < limit:
                    heapq.heappush(heap, item)
                elif item > heap[0]:
                    heapq.heapreplace(heap, item)
    if not q:
        return [(item[2], None) for item in heap]
    return [(row, round(score, 3)) for score, _, row in sorted(heap, reverse=True)]
