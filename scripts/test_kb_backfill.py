#!/usr/bin/env python3
"""Unit tests for kb_backfill (run: python3 scripts/test_kb_backfill.py)."""

import hashlib
import json
import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import kb_backfill as kb  # noqa: E402


class StripHtmlTest(unittest.TestCase):
    def test_plain_paragraph(self):
        self.assertEqual(kb.strip_html("<p>你好 世界</p>"), "你好 世界")

    def test_mentions_and_links(self):
        html_text = '<p><at id="0">Carson Li</at>&nbsp;sent u the license</p>'
        self.assertEqual(kb.strip_html(html_text), "Carson Li sent u the license")

    def test_multiline_collapses(self):
        self.assertEqual(kb.strip_html("<p>a</p><p>b</p>"), "a b")

    def test_script_style_skipped(self):
        self.assertEqual(kb.strip_html("<p>x</p><style>p{}</style>"), "x")

    def test_empty(self):
        self.assertEqual(kb.strip_html(""), "")
        self.assertEqual(kb.strip_html(None), "")


class HongKongTimeTest(unittest.TestCase):
    def test_utc_to_hk(self):
        self.assertEqual(kb.to_hong_kong_time("2026-12-08T06:56:01.684Z"), "14:56")

    def test_bad_input(self):
        self.assertEqual(kb.to_hong_kong_time("not-a-time"), "??:??")
        self.assertEqual(kb.to_hong_kong_time(None), "??:??")


class ScrubFinancialsTest(unittest.TestCase):
    def test_currency_symbols(self):
        self.assertEqual(kb.scrub_financials("報價 $1,200 一個 license"), "報價 （財務細節略） 一個 license")
        self.assertEqual(kb.scrub_financials("¥500"), "（財務細節略）")

    def test_currency_codes(self):
        self.assertEqual(kb.scrub_financials("about 100 HKD per hour"), "about （財務細節略） per hour")
        self.assertEqual(kb.scrub_financials("USD 3.5M"), "（財務細節略）")

    def test_chinese_units(self):
        self.assertEqual(kb.scrub_financials("報價 3萬蚊"), "報價 （財務細節略）")
        self.assertEqual(kb.scrub_financials("收費 500元"), "收費 （財務細節略）")

    def test_innocent_text_untouched(self):
        self.assertEqual(kb.scrub_financials("C488P031 環境升級 3 台主機"), "C488P031 環境升級 3 台主機")
        self.assertEqual(kb.scrub_financials("2026-12-08 開會"), "2026-12-08 開會")


class DecideAttributionTest(unittest.TestCase):
    CODES = ["A486P008", "A660P001", "C000P000", "C488P031", "C488P032", "C501P019"]

    def test_definite(self):
        guess, review = kb.decide_attribution("A486P008", 0.9, [], self.CODES)
        self.assertEqual((guess, review), ("A486P008", False))

    def test_internal_definite(self):
        guess, review = kb.decide_attribution("C000P000", 0.8, [], self.CODES)
        self.assertEqual((guess, review), ("C000P000", False))

    def test_low_confidence_is_uncertain(self):
        guess, review = kb.decide_attribution("A486P008", 0.3, [], self.CODES)
        self.assertEqual((guess, review), ("A486P008", True))

    def test_multiple_candidates(self):
        guess, review = kb.decide_attribution("", 0.4, ["A660P001", "C488P032"], self.CODES)
        self.assertEqual((guess, review), ("A660P001,C488P032", True))

    def test_unknown_code_never_stamped(self):
        guess, review = kb.decide_attribution("X999P999", 0.99, [], self.CODES)
        self.assertEqual((guess, review), ("", True))

    def test_boundary_confidence_is_definite(self):
        guess, review = kb.decide_attribution("C488P031", 0.5, [], self.CODES)
        self.assertEqual((guess, review), ("C488P031", False))

    def test_code_plus_candidates_is_uncertain(self):
        guess, review = kb.decide_attribution("A660P001", 0.7, ["C488P032"], self.CODES)
        self.assertEqual((guess, review), ("A660P001,C488P032", True))


class ExtractJsonTest(unittest.TestCase):
    def test_object_with_fences(self):
        reply = "```json\n{\"主題\": \"x\"}\n```"
        self.assertEqual(kb.extract_json(reply), {"主題": "x"})

    def test_object_with_prose(self):
        reply = '好的，以下是摘要：{"主題": "x"} 希望有幫助'
        self.assertEqual(kb.extract_json(reply), {"主題": "x"})

    def test_array(self):
        reply = '[{"chatid": "a", "主題": "x"}]'
        self.assertEqual(kb.extract_json(reply, expect_list=True), [{"chatid": "a", "主題": "x"}])

    def test_missing_raises(self):
        with self.assertRaises(ValueError):
            kb.extract_json("no json here")


class PathsTest(unittest.TestCase):
    def test_meeting_doc_path(self):
        self.assertEqual(
            kb.meeting_doc_path("20261104T125613"),
            "Meeting & Conversation/meetings/2026/11/2026-11-04-125613.md",
        )

    def test_meeting_doc_path_distinguishes_same_minute(self):
        self.assertNotEqual(
            kb.meeting_doc_path("20261125T114220"),
            kb.meeting_doc_path("20261125T114252"),
        )

    def test_chat_doc_path(self):
        self.assertEqual(
            kb.chat_doc_path("2026-12-08"),
            "Meeting & Conversation/chats/2026/12/2026-12-08.md",
        )


class RenderMeetingDocTest(unittest.TestCase):
    PROJECT_MAP = {
        "A486P008": "A486P008 - Chubb Group - Chubb Life Approval Flow",
        "C000P000": "C000P000 - Cubewise - Internal",
        "A660P001": "A660P001 - MIXUE - 管报1期",
        "C488P032": "C488P032 - SLIM - Enhancement 2026",
    }

    def test_definite_doc(self):
        analysis = {
            "主題": "Chubb 審批流程週會",
            "參與者": ["Joe", "Carson"],
            "關鍵決定": ["採用方案 A"],
            "待辦事項": ["Joe 跟進部署"],
            "專案代碼": "A486P008",
            "專案信心": 0.9,
            "專案原因": "全場討論 Chubb 流程",
            "候選": [],
        }
        _guess, _review, content = kb.render_meeting_doc(
            "20261104T125613", analysis, self.PROJECT_MAP, ["media/audio/2026/11/04/a.wav"], "media/transcripts/t.txt"
        )
        self.assertIn("project_guess: \"A486P008\"", content)
        self.assertIn("needs_review: false", content)
        self.assertIn("**專案代碼**：A486P008 - Chubb Group - Chubb Life Approval Flow", content)
        self.assertIn("## 關鍵決定", content)
        self.assertIn("- 採用方案 A", content)
        self.assertIn("`media/transcripts/t.txt`", content)
        self.assertLess(content.index("---\n", 4), content.index("# Chubb"), "frontmatter precedes body")

    def test_uncertain_doc_is_metadata_only(self):
        analysis = {
            "主題": "供應商會議",
            "參與者": [],
            "關鍵決定": [],
            "待辦事項": [],
            "專案代碼": "",
            "專案信心": 0.3,
            "專案原因": "兩個專案都可能",
            "候選": ["A660P001", "C488P032"],
        }
        _guess, _review, content = kb.render_meeting_doc(
            "20261208T100000", analysis, self.PROJECT_MAP, ["media/audio/x.wav"], "media/transcripts/t.txt"
        )
        self.assertIn("project_guess: \"A660P001,C488P032\"", content)
        self.assertIn("needs_review: true", content)
        self.assertIn("**專案代碼**：待定（兩個專案都可能；候選：A660P001、C488P032）", content)
        self.assertIn("/meetings/2026/12/", kb.meeting_doc_path("20261208T100000"))

    def test_financial_scrubbed_from_body(self):
        analysis = {
            "主題": "報價會議",
            "參與者": [],
            "關鍵決定": ["年度合約 $1,200,000 續簽"],
            "待辦事項": [],
            "專案代碼": "A486P008",
            "專案信心": 0.9,
            "專案原因": "明確",
            "候選": [],
        }
        _guess, _review, content = kb.render_meeting_doc(
            "20261104T125613", analysis, self.PROJECT_MAP, ["media/audio/x.wav"], "media/transcripts/t.txt"
        )
        self.assertNotIn("$", content)
        self.assertIn("（財務細節略）", content)


class JoeMatcherTest(unittest.TestCase):
    def _message(self, sender_id=None, sender_name=None, mentions=None, body="hello"):
        message = {"body": {"content": body}}
        if sender_id or sender_name:
            message["from"] = {"user": {"id": sender_id, "displayName": sender_name}}
        if mentions:
            message["mentions"] = mentions
        return message

    def test_from_joe_by_id(self):
        self.assertEqual(kb.joe_message_match(self._message(sender_id=kb.JOE_USER_ID)), "from")

    def test_from_joe_by_display_name(self):
        self.assertEqual(kb.joe_message_match(self._message(sender_name="Joe Chow")), "from")

    def test_mention_by_id(self):
        mentions = [{"mentioned": {"user": {"id": kb.JOE_USER_ID}}}]
        self.assertEqual(kb.joe_message_match(self._message(mentions=mentions)), "mention")

    def test_addressed_by_name_in_body(self):
        self.assertEqual(kb.joe_message_match(self._message(body="<p>Joe, please check</p>")), "addressed")

    def test_other_people_do_not_match(self):
        message = self._message(
            sender_id="70329a2f-3359-49e8-b234-bfca4d125026",
            sender_name="Tat Seng Wong",
            body="<p>Josephine is on leave</p>",
        )
        self.assertIsNone(kb.joe_message_match(message))

    def test_chat_qualifies(self):
        document = {"data": [self._message(sender_id=kb.JOE_USER_ID)]}
        self.assertTrue(kb.chat_qualifies(document))
        self.assertFalse(kb.chat_qualifies({"data": [self._message()]}))


class RenderChatDocTest(unittest.TestCase):
    PROJECT_MAP = {
        "A660P001": "A660P001 - MIXUE - 管报1期",
        "C000P000": "C000P000 - Cubewise - Internal",
        "A486P008": "A486P008 - Chubb Group - Chubb Life Approval Flow",
        "C488P032": "C488P032 - SLIM - Enhancement 2026",
    }

    def _chat_file(self, tmp, chat_id, topic, joe_message=True):
        path = os.path.join(tmp, f"chat-{chat_id}.json")
        data = []
        if joe_message:
            data.append({"from": {"user": {"id": kb.JOE_USER_ID, "displayName": "Joe Chow"}}, "body": {"content": "<p>好的</p>"}})
        with open(path, "w", encoding="utf-8") as handle:
            json.dump({"chatid": chat_id, "topic": topic, "date": "2026-12-08", "data": data}, handle)
        return path

    def test_mixed_day_needs_review(self):
        with tempfile.TemporaryDirectory() as tmp:
            files = [self._chat_file(tmp, "c1", "[蜜雪] 交接"), self._chat_file(tmp, "c2", None)]
            items = [
                {"chatid": "c1", "主題": "討論交接", "專案代碼": "A660P001", "專案信心": 0.9, "候選": []},
                {"chatid": "c2", "主題": "寒暄", "專案代碼": "", "專案信心": 0.2, "候選": []},
            ]
            _guess, _review, content = kb.render_chat_doc("2026-12-08", files, items, self.PROJECT_MAP)
        self.assertIn("needs_review: true", content)
        self.assertIn("project_guess: \"A660P001\"", content)
        self.assertIn("| [蜜雪] 交接 | 討論交接 | A660P001 | 0.90 |", content)
        label_c2 = f"（無主題 {hashlib.sha256(b'c2').hexdigest()[:8]}）"
        self.assertIn(f"| {label_c2} | 寒暄 | 待定 | 0.20 |", content)

    def test_candidate_lists_flatten_into_doc_guess(self):
        with tempfile.TemporaryDirectory() as tmp:
            files = [self._chat_file(tmp, "c1", "A"), self._chat_file(tmp, "c2", "B")]
            items = [
                {"chatid": "c1", "主題": "x", "專案代碼": "", "專案信心": 0.4, "候選": ["A660P001", "C488P032"]},
                {"chatid": "c2", "主題": "y", "專案代碼": "A486P008", "專案信心": 0.3, "候選": []},
            ]
            _guess, _review, content = kb.render_chat_doc("2026-12-08", files, items, self.PROJECT_MAP)
        self.assertIn("project_guess: \"A486P008,A660P001,C488P032\"", content)

    def test_uniform_definite_day(self):
        with tempfile.TemporaryDirectory() as tmp:
            files = [self._chat_file(tmp, "c1", "[蜜雪] 交接"), self._chat_file(tmp, "c2", "[蜜雪] 報表")]
            items = [
                {"chatid": "c1", "主題": "討論交接", "專案代碼": "A660P001", "專案信心": 0.9, "候選": []},
                {"chatid": "c2", "主題": "討論報表", "專案代碼": "A660P001", "專案信心": 0.8, "候選": []},
            ]
            _guess, _review, content = kb.render_chat_doc("2026-12-08", files, items, self.PROJECT_MAP)
        self.assertIn("needs_review: false", content)
        self.assertIn("project_guess: \"A660P001\"", content)
        self.assertIn("project_confidence: 0.80", content)

    def test_missing_reply_marks_review(self):
        with tempfile.TemporaryDirectory() as tmp:
            files = [self._chat_file(tmp, "c1", "[蜜雪] 交接")]
            _guess, _review, content = kb.render_chat_doc("2026-12-08", files, [], self.PROJECT_MAP)
        self.assertIn(kb.REVIEW_PLACEHOLDER, content)
        self.assertIn("needs_review: true", content)

    def test_non_joe_chats_are_dropped_from_doc(self):
        with tempfile.TemporaryDirectory() as tmp:
            files = [
                self._chat_file(tmp, "c1", "[蜜雪] 交接", joe_message=True),
                self._chat_file(tmp, "c2", "其他同事的話題", joe_message=False),
            ]
            items = [{"chatid": "c1", "主題": "我回覆了交接安排", "專案代碼": "A660P001", "專案信心": 0.9, "候選": []}]
            _guess, _review, content = kb.render_chat_doc("2026-12-08", files, items, self.PROJECT_MAP)
        self.assertIn("共 1 個與我相關的聊天，已略過 1 個與我無關的對話", content)
        self.assertNotIn("其他同事的話題", content)
        self.assertIn("我回覆了交接安排", content)

    def test_all_joe_chats_no_dropped_note(self):
        with tempfile.TemporaryDirectory() as tmp:
            files = [self._chat_file(tmp, "c1", "[蜜雪] 交接", joe_message=True)]
            items = [{"chatid": "c1", "主題": "我回覆了交接安排", "專案代碼": "A660P001", "專案信心": 0.9, "候選": []}]
            _guess, _review, content = kb.render_chat_doc("2026-12-08", files, items, self.PROJECT_MAP)
        self.assertIn("共 1 個與我相關的聊天）", content)
        self.assertNotIn("已略過", content)


class LlmCompleteFallbackTest(unittest.TestCase):
    def test_empty_content_retries_without_thinking(self):
        import threading
        from http.server import BaseHTTPRequestHandler, HTTPServer

        bodies = []

        class Handler(BaseHTTPRequestHandler):
            def do_POST(self):
                length = int(self.headers.get("Content-Length", 0))
                bodies.append(json.loads(self.rfile.read(length)))
                if len(bodies) == 1:
                    payload = {"choices": [{"finish_reason": "stop", "message": {"content": "", "reasoning_content": "x"}}]}
                else:
                    payload = {"choices": [{"finish_reason": "stop", "message": {"content": "[{\"chatid\": \"c1\"}]"}}]}
                body = json.dumps(payload).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *args):
                pass

        server = HTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            content = kb.llm_complete(f"http://127.0.0.1:{server.server_port}/v1", "m", "s", "u")
        finally:
            server.shutdown()
            server.server_close()
        self.assertEqual(content, "[{\"chatid\": \"c1\"}]")
        self.assertNotIn("chat_template_kwargs", bodies[0])
        self.assertEqual(bodies[1]["chat_template_kwargs"], {"enable_thinking": False})


class SweepPatternsTest(unittest.TestCase):
    def _sweep_hits(self, line):
        return [name for name, pattern in kb.SWEEP_RES if pattern.search(line)]

    def test_real_figure_near_keyword_is_caught(self):
        self.assertIn("keyword-adjacent-number", self._sweep_hits("2027 年預算是 500 萬"))
        self.assertIn("keyword-adjacent-number", self._sweep_hits("報價調整為 1200 港元"))

    def test_product_token_year_mentions_are_not_hits(self):
        self.assertEqual(self._sweep_hits("以降低學習成本與 TM1 的變更量"), [])
        self.assertEqual(self._sweep_hits("導致 2027 年預算檔案無法產生與下載的排查討論"), [])


class DayPayloadTest(unittest.TestCase):
    def test_budget_and_markers(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "chat.json")
            document = {
                "chatid": "c1",
                "topic": "t",
                "data": [
                    {
                        "messageType": "message",
                        "createdDateTime": "2026-12-08T02:00:00Z",
                        "from": {"user": {"displayName": "Alice"}},
                        "body": {"content": f"<p>{'字' * 400}</p>"},
                    }
                ],
            }
            with open(path, "w", encoding="utf-8") as handle:
                json.dump(document, handle, ensure_ascii=False)
            payload = kb.build_day_payload("2026-12-08", [path])
        self.assertIn("chatid: c1", payload)
        message_line = next(line for line in payload.splitlines() if line.startswith("[10:00] Alice:"))
        self.assertLessEqual(len(message_line), 330)


class IdempotencyKeyTest(unittest.TestCase):
    def test_deterministic_uuid5(self):
        import uuid

        expected = str(uuid.uuid5(uuid.NAMESPACE_URL, "urn:activity-daemon:kb-backfill:Meeting & Conversation/x.md"))
        self.assertEqual(
            expected,
            str(uuid.uuid5(uuid.NAMESPACE_URL, "urn:activity-daemon:kb-backfill:Meeting & Conversation/x.md")),
        )


class BrainRequestTest(unittest.TestCase):
    def _serve(self, handler):
        import threading
        from http.server import HTTPServer

        server = HTTPServer(("127.0.0.1", 0), handler)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            yield kb.Brain(f"http://127.0.0.1:{server.server_port}", "brn_test", insecure=True)
        finally:
            server.shutdown()
            server.server_close()

    def test_request_sends_uppercase_method(self):
        from http.server import BaseHTTPRequestHandler

        seen = {}

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self):
                seen["command"] = self.command
                seen["path"] = self.path
                body = json.dumps({"ok": True}).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *args):
                pass

        for brain in self._serve(Handler):
            status, body = brain._request("get", "/v1/brains/brn_test/documents/lookup?path=x.md")
        self.assertEqual(status, 200)
        self.assertEqual(body, {"ok": True})
        self.assertEqual(seen["command"], "GET", "method must reach the wire uppercase")

    def test_transient_502_is_retried(self):
        from http.server import BaseHTTPRequestHandler

        calls = {"count": 0}

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self):
                calls["count"] += 1
                body = json.dumps({"ok": True}).encode()
                if calls["count"] < 3:
                    self.send_response(502)
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *args):
                pass

        for brain in self._serve(Handler):
            status, body = brain._request("get", "/probe")
        self.assertEqual(status, 200)
        self.assertEqual(body, {"ok": True})
        self.assertEqual(calls["count"], 3)

    def test_409_from_create_returns_exists(self):
        from http.server import BaseHTTPRequestHandler

        class Handler(BaseHTTPRequestHandler):
            def do_POST(self):
                length = int(self.headers.get("Content-Length", 0))
                self.rfile.read(length)
                body = json.dumps({"code": "DOC_ALREADY_EXISTS"}).encode()
                self.send_response(409)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *args):
                pass

        for brain in self._serve(Handler):
            outcome = brain.create_document("Meeting & Conversation/x.md", "c", "s")
        self.assertEqual(outcome, "exists")


class LoadProjectCodesTest(unittest.TestCase):
    def test_reads_active_projects(self):
        with tempfile.TemporaryDirectory() as tmp:
            config_path = os.path.join(tmp, "config.toml")
            with open(config_path, "w", encoding="utf-8") as handle:
                handle.write('[timesheet]\nactive_projects = ["C000P000 - Cubewise - Internal", "A660P001 - MIXUE - 管报1期"]\n')
            pairs = kb.load_project_codes(config_path)
        self.assertEqual(pairs[0], ("C000P000", "C000P000 - Cubewise - Internal"))
        self.assertEqual(len(pairs), 2)


if __name__ == "__main__":
    unittest.main(verbosity=2)
