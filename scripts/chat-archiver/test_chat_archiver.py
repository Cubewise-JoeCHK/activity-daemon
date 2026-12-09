#!/usr/bin/env python3
"""Tests for chat_archiver (stdlib unittest; run: python3 test_chat_archiver.py)."""
from __future__ import annotations

import hashlib
import json
import logging
import os
import sys
import tempfile
import threading
import unittest
import urllib.error
from collections import Counter
from datetime import date, timedelta
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import chat_archiver as ca


class TestArchiveFilename(unittest.TestCase):
    def test_maps_unsafe_chars_and_keeps_safe_ones(self):
        name = ca.archive_filename("19:abc@thread.v2")
        self.assertTrue(name.endswith(".json"))
        stem = name[: -len(".json")]
        self.assertRegex(stem, r"^[A-Za-z0-9._-]+$")
        self.assertNotIn(":", stem)
        self.assertNotIn("@", stem)

    def test_deterministic(self):
        self.assertEqual(ca.archive_filename("19:abc@thread.v2"), ca.archive_filename("19:abc@thread.v2"))

    def test_hash_suffix_separates_colliding_stems(self):
        self.assertNotEqual(ca.archive_filename("a:b"), ca.archive_filename("a/c"))
        self.assertEqual(ca.archive_filename("a:b")[:2], "a_")

    def test_long_chatid_is_bounded(self):
        name = ca.archive_filename("x" * 500)
        self.assertLessEqual(len(name), ca.FILENAME_STEM_MAX + 20)

    def test_non_ascii_chatid(self):
        name = ca.archive_filename("19:ünïcode@thread.v2")
        self.assertRegex(name, r"^[A-Za-z0-9._-]+\.json$")

    def test_hash_ties_to_original_chatid(self):
        digest = hashlib.sha256("19:abc@thread.v2".encode("utf-8")).hexdigest()[:8]
        self.assertTrue(ca.archive_filename("19:abc@thread.v2").endswith(f".{digest}.json"))


class TestBackfillDates(unittest.TestCase):
    def test_inclusive_range(self):
        got = ca.compute_backfill_dates(date(2026, 11, 30), date(2026, 12, 2))
        self.assertEqual(got, [date(2026, 11, 30), date(2026, 12, 1), date(2026, 12, 2)])

    def test_single_day(self):
        self.assertEqual(ca.compute_backfill_dates(date(2026, 12, 8), date(2026, 12, 8)), [date(2026, 12, 8)])

    def test_empty_when_start_after_end(self):
        self.assertEqual(ca.compute_backfill_dates(date(2026, 12, 9), date(2026, 12, 8)), [])


class TestState(unittest.TestCase):
    def test_roundtrip(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "state.json"
            state = ca.fresh_state()
            state["days"]["2026-12-08"] = {"a.11111111.json": "archived"}
            ca.save_state(path, state)
            loaded = ca.load_state(path)
            self.assertEqual(loaded["days"]["2026-12-08"]["a.11111111.json"], "archived")

    def test_missing_file_is_fresh(self):
        with tempfile.TemporaryDirectory() as tmp:
            self.assertEqual(ca.load_state(Path(tmp) / "state.json"), {"version": 1, "days": {}})

    def test_corrupt_file_is_set_aside(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "state.json"
            path.write_text("{not json", encoding="utf-8")
            state = ca.load_state(path)
            self.assertEqual(state, {"version": 1, "days": {}})
            bad_files = list(Path(tmp).glob("state.json.bad-*"))
            self.assertEqual(len(bad_files), 1)
            self.assertEqual(bad_files[0].read_text(encoding="utf-8"), "{not json")

    def test_unreadable_file_is_fatal(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "state.json"
            path.mkdir()
            with self.assertRaises(RuntimeError):
                ca.load_state(path)


class TestDescribeRequestError(unittest.TestCase):
    def test_http_error_never_leaks_url(self):
        error = urllib.error.HTTPError(
            url="https://example.com/invoke?sig=TOPSECRET",
            code=502,
            msg="NoResponse",
            hdrs=None,
            fp=None,
        )
        rendered = ca.describe_request_error(error)
        self.assertIn("502", rendered)
        self.assertNotIn("sig=", rendered)
        self.assertNotIn("TOPSECRET", rendered)
        self.assertNotIn("example.com", rendered)

    def test_url_error_renders_reason(self):
        error = urllib.error.URLError("timed out")
        self.assertEqual(ca.describe_request_error(error), "network error: timed out")


class TestAttemptWithRetries(unittest.TestCase):
    def test_retries_then_succeeds(self):
        calls = {"count": 0}

        def flaky():
            calls["count"] += 1
            if calls["count"] < 3:
                raise urllib.error.URLError("transient")
            return "ok"

        with mock.patch.object(ca.time, "sleep") as sleeper:
            result, error = ca.attempt_with_retries("probe", flaky, retries=3, backoff_seconds=2.0)
        self.assertEqual(result, "ok")
        self.assertIsNone(error)
        self.assertEqual(calls["count"], 3)
        self.assertEqual([c.args[0] for c in sleeper.call_args_list], [2.0, 4.0])

    def test_exhausted_retries_render_error_without_url(self):
        def broken():
            raise urllib.error.HTTPError("https://x?sig=SECRET", 502, "NoResponse", None, None)

        with mock.patch.object(ca.time, "sleep"):
            result, error = ca.attempt_with_retries("probe", broken, retries=1)
        self.assertIsNone(result)
        self.assertIn("502", error)
        self.assertNotIn("sig=SECRET", error)

    def test_abort_on_stops_retries_without_sleep(self):
        calls = {"count": 0}

        def broken():
            calls["count"] += 1
            raise ca.ChatInaccessibleError("no access")

        with mock.patch.object(ca.time, "sleep") as sleeper:
            with self.assertRaises(ca.ChatInaccessibleError):
                ca.attempt_with_retries("probe", broken, retries=3, abort_on=(ca.ChatInaccessibleError,))
        self.assertEqual(calls["count"], 1)
        sleeper.assert_not_called()


class TestConfigFromEnv(unittest.TestCase):
    def base_env(self):
        return {
            "LIST_CHATS_URL": "https://example.com/list?sig=x",
            "GET_CHAT_URL": "https://example.com/get?sig=x",
        }

    def test_defaults_apply(self):
        config = ca.Config.from_env(self.base_env())
        self.assertEqual(config.hub_url, "http://127.0.0.1:8080")
        self.assertEqual(config.data_dir, Path("/data"))
        self.assertEqual(config.backfill_start, date(2026, 11, 1))
        self.assertEqual(config.delay_seconds, 0.5)
        self.assertIsNone(config.hub_token)

    def test_missing_urls_rejected(self):
        with self.assertRaises(ca.ConfigError):
            ca.Config.from_env({})
        with self.assertRaises(ca.ConfigError):
            ca.Config.from_env({"LIST_CHATS_URL": "https://x", "GET_CHAT_URL": ""})

    def test_bad_backfill_start_rejected(self):
        env = self.base_env() | {"BACKFILL_START": "2026/11/01"}
        with self.assertRaises(ca.ConfigError):
            ca.Config.from_env(env)

    def test_bad_delay_rejected(self):
        env = self.base_env() | {"CHAT_DELAY_SECONDS": "soon"}
        with self.assertRaises(ca.ConfigError):
            ca.Config.from_env(env)

    def test_overrides_apply(self):
        env = self.base_env() | {
            "HUB_URL": "http://100.115.215.10:8080/",
            "HUB_TOKEN": "t0ken",
            "CHAT_ARCHIVER_DATA": "/tmp/archiver",
            "BACKFILL_START": "2026-12-01",
            "CHAT_DELAY_SECONDS": "0",
            "CHAT_HTTP_TIMEOUT_SECONDS": "120",
        }
        config = ca.Config.from_env(env)
        self.assertEqual(config.hub_url, "http://100.115.215.10:8080")
        self.assertEqual(config.hub_token, "t0ken")
        self.assertEqual(config.data_dir, Path("/tmp/archiver"))
        self.assertEqual(config.backfill_start, date(2026, 12, 1))
        self.assertEqual(config.delay_seconds, 0.0)
        self.assertEqual(config.http_timeout_seconds, 120.0)


CHAT_A = "19:abc@thread.v2"
CHAT_B = "19:meeting_zh@thread.v2"
CHAT_BAD = "19:broken@thread.v2"
CHAT_A_MESSAGES = [{"id": "m1", "body": {"content": "hello"}}]
CHAT_B_MESSAGES = [{"id": "m2", "body": {"content": "世界"}}]


class FakeEndpointsHandler(BaseHTTPRequestHandler):
    """Fake PA triggers + fake hub ingest, recording every request.

    message_table maps (chatid, date) to a message list, or None to answer
    HTTP 502 (the documented signature of an unusable chatid); dates absent
    from the table answer {"data": []} (empty day).
    """

    lock = threading.Lock()
    requests: list[tuple[str, str, bytes, dict[str, str]]] = []
    message_table: dict[tuple[str, str], list | None] = {}

    def _record(self, body: bytes):
        with self.lock:
            self.requests.append((self.command, self.path, body, dict(self.headers)))

    def _respond(self, status: int, payload: dict | None):
        raw = json.dumps(payload).encode("utf-8") if payload is not None else b""
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        if raw:
            self.wfile.write(raw)

    def do_GET(self):
        self._record(b"")
        if self.path == "/list":
            self._respond(200, {
                "data": {"value": [
                    {"id": CHAT_A, "topic": "Topic A", "createdDateTime": "2026-11-01T00:00:00Z", "lastUpdatedDateTime": "2026-12-08T00:00:00Z"},
                    {"id": CHAT_B, "topic": None},
                    {"id": CHAT_BAD},
                ]}
            })
        else:
            self._respond(404, None)

    def do_POST(self):
        length = int(self.headers.get("Content-Length", 0))
        body = self.rfile.read(length)
        self._record(body)
        if self.path == "/get":
            payload = json.loads(body)
            messages = self.message_table.get((payload.get("chatid"), payload.get("date")), [])
            if messages is None:
                self._respond(502, None)
            else:
                self._respond(200, {"data": messages})
        else:
            self._respond(404, None)

    def do_PUT(self):
        length = int(self.headers.get("Content-Length", 0))
        body = self.rfile.read(length)
        self._record(body)
        expected = hashlib.sha256(body).hexdigest()
        if self.headers.get("X-SHA256") != expected:
            self._respond(400, {"error": "sha mismatch"})
            return
        self._respond(200, {"stored": self.path, "bytes": len(body), "sha256": expected})

    def log_message(self, format, *args):
        pass


def stop_server(server: ThreadingHTTPServer) -> None:
    """Stop and release a test HTTP server (shutdown loop, close socket)."""
    server.shutdown()
    server.server_close()


class TestMain(unittest.TestCase):
    def test_missing_config_exits_two(self):
        with mock.patch.dict(os.environ, {}, clear=True):
            self.assertEqual(ca.main(), 2)


class TestRunArchiveEndToEnd(unittest.TestCase):
    def setUp(self):
        logging.getLogger("chat-archiver").setLevel(logging.CRITICAL)
        sleeper = mock.patch.object(ca.time, "sleep")
        self.addCleanup(sleeper.stop)
        sleeper.start()
        self.server = self.start_server(FakeEndpointsHandler)
        self.base = f"http://127.0.0.1:{self.server.server_address[1]}"
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.today = ca.hongkong_today()
        self.day1 = (self.today - timedelta(days=2)).isoformat()
        self.day2 = (self.today - timedelta(days=1)).isoformat()
        FakeEndpointsHandler.message_table = {
            (CHAT_A, self.day1): CHAT_A_MESSAGES,
            (CHAT_B, self.day1): CHAT_B_MESSAGES,
            (CHAT_B, self.day2): CHAT_B_MESSAGES,
            (CHAT_BAD, self.day1): None,
            (CHAT_BAD, self.day2): None,
        }

    def start_server(self, handler) -> ThreadingHTTPServer:
        server = ThreadingHTTPServer(("127.0.0.1", 0), handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(stop_server, server)
        return server

    def config(self, start: str) -> ca.Config:
        return ca.Config(
            list_chats_url=f"{self.base}/list",
            get_chat_url=f"{self.base}/get",
            hub_url=self.base,
            hub_token=None,
            data_dir=Path(self.tmp.name) / "state",
            backfill_start=date.fromisoformat(start),
            delay_seconds=0.0,
            http_timeout_seconds=10.0,
        )

    def posted_gets(self):
        return [r for r in FakeEndpointsHandler.requests if r[0] == "POST" and r[1] == "/get"]

    def put_paths(self):
        return [r[1] for r in FakeEndpointsHandler.requests if r[0] == "PUT"]

    def test_backfill_uploads_and_state_skips_reruns(self):
        with mock.patch.object(ca, "hongkong_today", return_value=self.today):
            FakeEndpointsHandler.requests.clear()
            first = ca.run_archive(self.config(self.day1))
        self.assertEqual(first, 0, "the permanently-502 chat is no-access, not a failure")
        self.assertEqual(
            sorted(self.put_paths()),
            sorted([
                f"/ingest/media/chats/{self.day1}/" + ca.archive_filename(CHAT_A),
                f"/ingest/media/chats/{self.day1}/" + ca.archive_filename(CHAT_B),
                f"/ingest/media/chats/{self.day2}/" + ca.archive_filename(CHAT_B),
            ]),
            "chat A day2 is an empty day, chat bad is no-access on both days",
        )
        put_bodies = [r[2] for r in FakeEndpointsHandler.requests if r[0] == "PUT"]
        docs = [json.loads(body) for body in put_bodies]
        for doc in docs:
            self.assertEqual(set(doc), {"chatid", "topic", "date", "fetched_at", "data"})
        doc_a = next(d for d in docs if d["chatid"] == CHAT_A)
        self.assertEqual(doc_a["data"], CHAT_A_MESSAGES)
        self.assertEqual(doc_a["topic"], "Topic A")
        self.assertEqual(doc_a["date"], self.day1)
        self.assertRegex(doc_a["fetched_at"], r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\+08:00$")
        doc_b = next(d for d in docs if d["chatid"] == CHAT_B)
        self.assertEqual(doc_b["data"], CHAT_B_MESSAGES)
        self.assertIsNone(doc_b["topic"])

        with mock.patch.object(ca, "hongkong_today", return_value=self.today):
            FakeEndpointsHandler.requests.clear()
            second = ca.run_archive(self.config(self.day1))
        self.assertEqual(second, 0)
        self.assertEqual(self.put_paths(), [], "already archived chat-days must not be re-uploaded")
        self.assertEqual(
            self.posted_gets(),
            [],
            "archived, empty and no-access chat-days are all skipped on the second run",
        )
        state = json.loads((Path(self.tmp.name) / "state" / "state.json").read_text(encoding="utf-8"))
        self.assertEqual(state["days"][self.day1][ca.archive_filename(CHAT_A)], "archived")
        self.assertEqual(state["days"][self.day2][ca.archive_filename(CHAT_A)], "empty")
        self.assertEqual(state["days"][self.day1][ca.archive_filename(CHAT_BAD)], "noaccess")
        self.assertEqual(state["days"][self.day2][ca.archive_filename(CHAT_BAD)], "noaccess")

    def test_single_day_window_posts_documented_shape(self):
        with mock.patch.object(ca, "hongkong_today", return_value=self.today):
            FakeEndpointsHandler.requests.clear()
            code = ca.run_archive(self.config(self.day2))
        self.assertEqual(code, 0, "the 502 chat is a no-access skip, not a failure")
        self.assertEqual(sorted(self.put_paths()), [f"/ingest/media/chats/{self.day2}/" + ca.archive_filename(CHAT_B)])
        gets = [json.loads(r[2]) for r in self.posted_gets()]
        self.assertEqual(
            Counter((g["chatid"], g["date"]) for g in gets),
            Counter({
                (CHAT_A, self.day2): 1,
                (CHAT_B, self.day2): 1,
                (CHAT_BAD, self.day2): 1,
            }),
            "healthy chats and the inaccessible chat fire exactly once - no retries on 502",
        )
        list_requests = [r for r in FakeEndpointsHandler.requests if r[1] == "/list"]
        self.assertEqual(
            [(r[0], r[2]) for r in list_requests],
            [("GET", b"")],
            "the list-chats trigger is called with GET and no body",
        )

    def test_list_shape_mismatch_is_fatal(self):
        class ShapeHandler(FakeEndpointsHandler):
            def do_GET(self):
                self._record(b"")
                if self.path == "/list":
                    self._respond(200, {"unexpected": "shape"})
                else:
                    self._respond(404, None)

        self.server = self.start_server(ShapeHandler)
        self.base = f"http://127.0.0.1:{self.server.server_address[1]}"
        with mock.patch.object(ca, "hongkong_today", return_value=self.today):
            with self.assertRaises(RuntimeError):
                ca.run_archive(self.config(self.day2))


if __name__ == "__main__":
    unittest.main()
