import unicodedata

import cv2
import numpy as np

from analyzer import Frames
from catalog import LOG, MODELS, db, find_shot, is_current, source

FACE_MATCH = 0.50


def initialize_faces():
    with db() as sql:
        sql.executescript("""
            CREATE TABLE IF NOT EXISTS face_scans (
                shot_id TEXT PRIMARY KEY REFERENCES shots(id) ON DELETE CASCADE
            );
            CREATE TABLE IF NOT EXISTS shot_faces (
                id TEXT PRIMARY KEY, shot_id TEXT NOT NULL REFERENCES shots(id) ON DELETE CASCADE,
                position INTEGER NOT NULL, vector BLOB NOT NULL, image BLOB NOT NULL
            );
            CREATE INDEX IF NOT EXISTS shot_faces_by_shot ON shot_faces(shot_id, position);
            CREATE TABLE IF NOT EXISTS role_cast (
                project_key TEXT NOT NULL, role_key TEXT NOT NULL, role TEXT NOT NULL,
                face_id TEXT NOT NULL, label TEXT NOT NULL, vector BLOB NOT NULL,
                PRIMARY KEY (project_key, role_key)
            );
        """)


def name_key(value):
    return unicodedata.normalize("NFKC", value).strip().casefold()


def face_options(shot_id):
    with db() as sql:
        scanned = sql.execute("SELECT 1 FROM face_scans WHERE shot_id=?", (shot_id,)).fetchone()
        rows = sql.execute("SELECT id FROM shot_faces WHERE shot_id=? ORDER BY position", (shot_id,)).fetchall()
    return bool(scanned), [row["id"] for row in rows]


def face_image(face_id):
    with db() as sql:
        row = sql.execute("SELECT shot_id,image FROM shot_faces WHERE id=?", (face_id,)).fetchone()
    return row["image"] if row and find_shot(row["shot_id"]) else None


def project_roles(project):
    with db() as sql:
        rows = sql.execute("""
            SELECT role, face_id, label FROM role_cast WHERE project_key=? ORDER BY role_key
        """, (name_key(project),)).fetchall()
    return [dict(row) for row in rows]


def bind_role(project, role, face_id, label):
    project_key, role_key = name_key(project), name_key(role)
    with db() as sql:
        sql.execute("BEGIN IMMEDIATE")
        current = sql.execute("""
            SELECT role, face_id, label FROM role_cast WHERE project_key=? AND role_key=?
        """, (project_key, role_key)).fetchone()
        if current:
            if current["face_id"] != face_id:
                raise ValueError("这个项目的角色已有绑定，不能换成另一张脸")
            return dict(current)
        face = sql.execute("SELECT shot_id,vector FROM shot_faces WHERE id=?", (face_id,)).fetchone()
        if not face or not find_shot(face["shot_id"]):
            raise LookupError("人脸样本不可用，请在镜头里选一张已识别的脸")
        sql.execute("INSERT INTO role_cast VALUES (?,?,?,?,?,?)",
                    (project_key, role_key, role, face_id, label, face["vector"]))
    return {"role": role, "face_id": face_id, "label": label}


def matching_shots(project, role):
    with db() as sql:
        binding = sql.execute("""
            SELECT vector FROM role_cast WHERE project_key=? AND role_key=?
        """, (name_key(project), name_key(role))).fetchone()
        if not binding:
            raise LookupError("此项目的角色尚未绑定人脸")
        return match_vector(sql, binding["vector"])


def matching_reference(face_id):
    with db() as sql:
        face = sql.execute("SELECT vector FROM shot_faces WHERE id=?", (face_id,)).fetchone()
        if not face:
            raise LookupError("未找到参考人脸，请使用镜头详情返回的人脸 ID")
        return match_vector(sql, face["vector"])


def match_vector(sql, vector):
    reference = np.frombuffer(vector, dtype="<f4")
    matches = {}
    cursor = sql.execute("""
        SELECT sf.id, sf.shot_id, sf.vector FROM shot_faces sf
        JOIN shots s ON s.id=sf.shot_id JOIN films f ON f.id=s.film_id WHERE f.status='ready'
        ORDER BY sf.shot_id, sf.position
    """)
    while rows := cursor.fetchmany(512):
        vectors = np.stack([np.frombuffer(row["vector"], dtype="<f4") for row in rows])
        for row, similarity in zip(rows, vectors @ reference):
            if similarity < FACE_MATCH:
                continue
            prior = matches.get(row["shot_id"])
            if prior is None or similarity > prior[1]:
                matches[row["shot_id"]] = (row["id"], float(similarity))
    return matches


class FaceIndexer:
    def __init__(self, stop):
        self.stop = stop

    def samples(self, images):
        found = []
        for image in images:
            if not image:
                continue
            frame = cv2.imdecode(np.frombuffer(image, dtype=np.uint8), cv2.IMREAD_COLOR)
            if frame is None:
                continue
            self.detector.setInputSize((frame.shape[1], frame.shape[0]))
            _, boxes = self.detector.detect(frame)
            if boxes is None:
                continue
            for box in sorted(boxes, key=lambda item: item[2] * item[3], reverse=True)[:8]:
                if min(box[2], box[3]) < 26:
                    continue
                aligned = self.recognizer.alignCrop(frame, box)
                feature = self.recognizer.feature(aligned).reshape(-1)
                norm = np.linalg.norm(feature)
                if not np.isfinite(norm) or norm == 0:
                    continue
                vector = np.asarray(feature / norm, dtype="<f4")
                if any(float(vector @ prior) > 0.80 for prior, _ in found):
                    continue
                ok, jpg = cv2.imencode(".jpg", aligned, [cv2.IMWRITE_JPEG_QUALITY, 85])
                if ok:
                    found.append((vector, jpg.tobytes()))
        return found

    def scan(self):
        with db() as sql:
            rows = sql.execute("""
                SELECT s.id,s.start,s.end,f.path,f.fingerprint FROM shots s
                JOIN films f ON f.id=s.film_id LEFT JOIN face_scans fs ON fs.shot_id=s.id
                WHERE f.status='ready' AND s.caption IS NOT NULL AND fs.shot_id IS NULL
                ORDER BY f.path,s.ordinal LIMIT 96
            """).fetchall()
        if not rows:
            return False
        frames = None
        current_path = None
        try:
            for row in rows:
                if self.stop.is_set():
                    break
                if not is_current(row):
                    continue
                try:
                    if row["path"] != current_path:
                        if frames:
                            frames.close()
                        current_path = None
                        frames = Frames(source(row["path"]))
                        current_path = row["path"]
                    pictures, _ = frames.shot(row["start"], row["end"])
                    samples = self.samples(pictures)
                except (RuntimeError, OSError, cv2.error):
                    LOG.warning("镜头 %s 的人脸扫描不可用", row["id"], exc_info=True)
                    samples = []
                if not is_current(row):
                    continue
                with db() as sql:
                    sql.execute("BEGIN IMMEDIATE")
                    if not sql.execute("""
                        SELECT 1 FROM shots s JOIN films f ON f.id=s.film_id
                        WHERE s.id=? AND f.path=? AND f.status='ready'
                    """, (row["id"], row["path"])).fetchone():
                        continue
                    scanned = sql.execute("INSERT OR IGNORE INTO face_scans VALUES (?)", (row["id"],)).rowcount
                    if scanned:
                        sql.executemany("INSERT INTO shot_faces VALUES (?,?,?,?,?)", [
                            (f"{row['id']}-{position}", row["id"], position, vector.tobytes(), image)
                            for position, (vector, image) in enumerate(samples, 1)
                        ])
        finally:
            if frames:
                frames.close()
        return True

    def run(self):
        try:
            self.detector = cv2.FaceDetectorYN.create(
                str(MODELS / "face_detection_yunet_2023mar.onnx"), "", (640, 640), 0.86
            )
            self.recognizer = cv2.FaceRecognizerSF.create(
                str(MODELS / "face_recognition_sface_2021dec.onnx"), ""
            )
        except cv2.error:
            LOG.exception("人脸模型无法加载")
            return
        while not self.stop.is_set():
            try:
                if not self.scan():
                    self.stop.wait(3)
            except Exception:
                LOG.exception("人脸索引处理失败")
                self.stop.wait(5)
