"""Regression tests for MAJI-29 (Issue #16): FilmLibrary interview ASR, long-shot splitting, and bilingual search."""

from __future__ import annotations

import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

import numpy as np

APP_DIR = Path(__file__).resolve().parent / "App"
if str(APP_DIR) not in sys.path:
    sys.path.insert(0, str(APP_DIR))


class DummyEmbeddings:
    """Deterministic unit-vector encoder for fast offline unit tests."""

    def encode(self, value: str, query: bool = False) -> np.ndarray:
        vec = np.zeros(64, dtype="<f4")
        text = value.casefold()
        for idx, ch in enumerate(text):
            vec[(ord(ch) + idx * 7) % 64] += 1.0
        norm = float(np.linalg.norm(vec))
        return vec / max(norm, 1e-12)


class InterviewUpgradeTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="filmlib-test-")
        self.home = Path(self._tmp.name)
        (self.home / "Films").mkdir(parents=True, exist_ok=True)
        (self.home / "Data").mkdir(parents=True, exist_ok=True)
        os.environ["FILM_LIBRARY_HOME"] = str(self.home)

        import catalog
        import analyzer

        self.catalog = catalog
        self.analyzer = analyzer
        self._orig_paths = (
            catalog.ROOT,
            catalog.DATA,
            catalog.FILMS,
            analyzer.THUMBS,
            analyzer.SUBTITLES,
        )
        catalog.ROOT = self.home
        catalog.DATA = self.home / "Data"
        catalog.FILMS = self.home / "Films"
        analyzer.THUMBS = catalog.DATA / "Thumbnails"
        analyzer.SUBTITLES = catalog.DATA / "Subtitles"
        catalog.initialize()

    def tearDown(self) -> None:
        (
            self.catalog.ROOT,
            self.catalog.DATA,
            self.catalog.FILMS,
            self.analyzer.THUMBS,
            self.analyzer.SUBTITLES,
        ) = self._orig_paths
        self._tmp.cleanup()

    def test_short_movie_shot_is_not_split(self) -> None:
        cues = [(0.5, 4.0, "快跑！"), (4.2, 8.0, "别回头。")]
        segs = self.analyzer.subdivide_long_shot(0.0, 9.5, cues)
        self.assertEqual(segs, [(0.0, 9.5)])

    def test_silent_visual_long_shot_is_not_split(self) -> None:
        segs = self.analyzer.subdivide_long_shot(0.0, 48.0, [])
        self.assertEqual(segs, [(0.0, 48.0)])

    def test_fixed_camera_interview_splits_along_sentence_boundaries(self) -> None:
        # 60s fixed-camera interview with 15 crisp 4s sentences
        cues = [
            (i * 4.0 + 0.1, (i + 1) * 4.0 - 0.5, f"这是第{i + 1}段关于人工智能算力与芯片架构的深度访谈观点。")
            for i in range(15)
        ]
        segs = self.analyzer.subdivide_long_shot(0.0, 60.0, cues)
        self.assertGreaterEqual(len(segs), 4)
        self.assertLessEqual(len(segs), 6)
        self.assertAlmostEqual(segs[0][0], 0.0, places=3)
        self.assertAlmostEqual(segs[-1][1], 60.0, places=3)
        for prev, nxt in zip(segs, segs[1:]):
            self.assertAlmostEqual(prev[1], nxt[0], places=3)
        for s, e in segs:
            dur = e - s
            self.assertGreaterEqual(dur, 4.0)
            self.assertLessEqual(dur, 18.0)

    def test_sparse_dialogue_long_shot_splits_without_oversize_spans(self) -> None:
        cues = [
            (1.0, 26.0, "这是一段非常长没有中间切分的连续口播演讲内容，需要被均匀拆分成适合检索的片段长度。"),
            (27.0, 52.0, "这是第二段同样很长的口播内容，确保拆分算法不会产生超过上限的超长镜头。"),
        ]
        segs = self.analyzer.subdivide_long_shot(0.0, 55.0, cues)
        self.assertGreaterEqual(len(segs), 4)
        for s, e in segs:
            self.assertLessEqual(e - s, 18.01)
            self.assertGreaterEqual(e - s, 4.0)

    def test_non_chinese_dialogue_detection(self) -> None:
        self.assertTrue(
            self.analyzer.is_non_chinese_dialogue(
                "NVIDIA GPU compute has scaled one million times over the past decade."
            )
        )
        self.assertFalse(
            self.analyzer.is_non_chinese_dialogue(
                "过去十年里 NVIDIA GPU 的人工智能算力提升了整整一百万倍。"
            )
        )
        self.assertFalse(self.analyzer.is_non_chinese_dialogue("OK"))

    def test_analysis_stamp_preserves_existing_library_compatibility(self) -> None:
        sample = self.catalog.FILMS / "existing.mp4"
        sample.write_bytes(b"fake-video-bytes")
        stamp = self.catalog.signature(sample)
        self.assertTrue(stamp.endswith(":2"), f"Expected compatible :2 stamp, got {stamp}")

    def test_dialogue_bonus_ranks_matching_interview_quote_above_generic_talk(self) -> None:
        film_file = self.catalog.FILMS / "interview.mp4"
        film_file.write_bytes(b"fake-mp4-data")
        stamp = self.catalog.signature(film_file)
        emb = DummyEmbeddings()

        with self.catalog.db() as sql:
            sql.execute(
                "INSERT INTO films(id,path,title,fingerprint,status,phase,duration,done,total,added,updated) "
                "VALUES(?,?,?,?, 'ready','已入库', 60.0, 2, 2, 1, 1)",
                ("film-1", "interview.mp4", "深度访谈", stamp),
            )
            generic_cap = "两名穿西装的男子坐在演播室沙发上面对面交谈，中景，暖光"
            generic_tags = "人物、演播室、访谈、对话、中景"
            d1 = "我们今天先聊聊早餐吃了什么以及天气情况。"
            d2 = "未来十年量子计算和人工智能芯片算力将彻底改变药物研发。"
            for idx, dlg in enumerate((d1, d2), 1):
                vec = emb.encode(f"{generic_cap}。{generic_tags}。台词：{dlg}")
                sql.execute(
                    "INSERT INTO shots(id,film_id,ordinal,start,end,caption,tags,dialogue,vector) "
                    "VALUES(?,?,?,?,?,?,?,?,?)",
                    (f"shot-{idx}", "film-1", idx, (idx - 1) * 12.0, idx * 12.0, generic_cap, generic_tags, dlg, vec.tobytes()),
                )

        results = self.catalog.search(emb, "量子计算 芯片算力", limit=5)
        self.assertEqual(len(results), 2)
        self.assertEqual(results[0][0]["id"], "shot-2")
        self.assertGreater(results[0][1], results[1][1])

    def test_resolve_subtitles_uses_cached_asr_and_closes_vision_before_asr(self) -> None:
        film_file = self.catalog.FILMS / "talk.mp4"
        film_file.write_bytes(b"fake-talk-video")
        stamp = self.catalog.signature(film_file)
        film_row = {"id": "film-asr", "path": "talk.mp4", "title": "talk", "fingerprint": stamp}

        with self.catalog.db() as sql:
            sql.execute(
                "INSERT INTO films(id,path,title,fingerprint,status,phase,added,updated) "
                "VALUES(?,?,?,?, 'working','识别切点', 1, 1)",
                ("film-asr", "talk.mp4", "talk", stamp),
            )

        import threading
        an = self.analyzer.Analyzer(DummyEmbeddings(), threading.Event(), threading.Event())
        vision_closed = []
        an.vision.close = lambda: vision_closed.append(True)

        def fake_media(tool, args, timeout=120):
            # Write dummy wav file at last arg
            Path(args[-1]).write_bytes(b"RIFF....WAVE")
            return b""

        def fake_run(cmd, **kwargs):
            out_idx = cmd.index("--output") + 1
            Path(cmd[out_idx]).write_text(
                "1\n00:00:00,500 --> 00:00:04,500\n这是自动语音转写出来的访谈字幕。\n",
                encoding="utf-8",
            )
            return subprocess.CompletedProcess(cmd, 0, stdout=b"OK lang=zh", stderr=b"")

        streams = [{"codec_type": "video"}, {"codec_type": "audio"}]
        with (
            mock.patch.object(self.analyzer, "resolve_asr_command", return_value=["python"]),
            mock.patch.object(self.analyzer, "media", side_effect=fake_media),
            mock.patch.object(self.analyzer.subprocess, "run", side_effect=fake_run) as run_mock,
        ):
            cues = an.resolve_subtitles(film_row, film_file, streams)
            self.assertEqual(len(cues), 1)
            self.assertIn("自动语音转写", cues[0][2])
            self.assertEqual(vision_closed, [True], "Vision must close to free GPU VRAM before ASR")
            self.assertEqual(run_mock.call_count, 1)

            # Second call hits cached SRT without re-running Whisper
            cues_cached = an.resolve_subtitles(film_row, film_file, streams)
            self.assertEqual(cues_cached, cues)
            self.assertEqual(run_mock.call_count, 1)

    def test_resolve_subtitles_skips_asr_for_silent_video(self) -> None:
        film_file = self.catalog.FILMS / "silent.mp4"
        film_file.write_bytes(b"fake-silent")
        stamp = self.catalog.signature(film_file)
        film_row = {"id": "film-silent", "path": "silent.mp4", "title": "silent", "fingerprint": stamp}

        import threading
        an = self.analyzer.Analyzer(DummyEmbeddings(), threading.Event(), threading.Event())
        with mock.patch.object(self.analyzer, "resolve_asr_command") as asr_cmd:
            cues = an.resolve_subtitles(film_row, film_file, [{"codec_type": "video"}])
            self.assertEqual(cues, [])
            asr_cmd.assert_not_called()


if __name__ == "__main__":
    unittest.main(verbosity=2)
