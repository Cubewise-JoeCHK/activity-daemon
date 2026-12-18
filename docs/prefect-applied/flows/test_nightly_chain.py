"""Unit tests for the nightly chain flow's pure decision logic.

Run with the worker venv on the devbox:
    ~/.local/prefect-venv/bin/python -m unittest test_nightly_chain -v
"""

from __future__ import annotations

import json
import os
import tempfile
import unittest
from datetime import datetime, timedelta, timezone
from pathlib import Path
from zoneinfo import ZoneInfo

from nightly_chain import (
    HKT,
    chat_day_markers,
    chat_run_verdict,
    drafts_verdict,
    ks_newest_triggered_run,
    ks_run_verdict,
    ks_schedule_guard,
    parse_systemd_timestamp,
    summaries_fresh_pages,
    validate_modes,
)

CHAIN_START = datetime(2026, 12, 18, 0, 30, 0, tzinfo=HKT)


class TestParseSystemdTimestamp(unittest.TestCase):
    def test_parses_real_sample(self):
        parsed = parse_systemd_timestamp("Thu 2026-12-17 00:32:49 HKT")
        self.assertEqual(parsed, datetime(2026, 12, 17, 0, 32, 49, tzinfo=HKT))

    def test_empty_value(self):
        self.assertIsNone(parse_systemd_timestamp(""))

    def test_garbage_value(self):
        self.assertIsNone(parse_systemd_timestamp("not a timestamp"))


class TestChatRunVerdict(unittest.TestCase):
    def test_wait_while_active(self):
        props = {"ActiveState": "active", "ExecMainStatus": "", "ExecMainExitTimestamp": ""}
        self.assertEqual(chat_run_verdict(props, CHAIN_START), "wait")

    def test_pass_on_fresh_clean_exit(self):
        props = {
            "ActiveState": "inactive",
            "Result": "success",
            "ExecMainStatus": "0",
            "ExecMainExitTimestamp": "Fri 2026-12-18 00:32:49 HKT",
        }
        self.assertEqual(chat_run_verdict(props, CHAIN_START), "pass")

    def test_fail_on_fresh_failed_exit(self):
        props = {
            "ActiveState": "failed",
            "Result": "exit-code",
            "ExecMainStatus": "1",
            "ExecMainExitTimestamp": "Fri 2026-12-18 00:32:49 HKT",
        }
        self.assertEqual(chat_run_verdict(props, CHAIN_START), "fail")

    def test_wait_on_previous_nights_exit(self):
        props = {
            "ActiveState": "inactive",
            "Result": "success",
            "ExecMainStatus": "0",
            "ExecMainExitTimestamp": "Thu 2026-12-17 00:32:49 HKT",
        }
        self.assertEqual(chat_run_verdict(props, CHAIN_START), "wait")

    def test_wait_within_grace_before_chain_start(self):
        props = {
            "ActiveState": "inactive",
            "Result": "success",
            "ExecMainStatus": "0",
            "ExecMainExitTimestamp": "Fri 2026-12-18 00:25:00 HKT",
        }
        self.assertEqual(chat_run_verdict(props, CHAIN_START), "pass")

    def test_wait_without_timestamp(self):
        props = {"ActiveState": "inactive", "Result": "success", "ExecMainStatus": "0", "ExecMainExitTimestamp": ""}
        self.assertEqual(chat_run_verdict(props, CHAIN_START), "wait")


class TestKsRunVerdict(unittest.TestCase):
    def epoch(self, moment: datetime) -> int:
        return int(moment.timestamp() * 1000)

    def test_pass_on_fresh_settled_ok_run(self):
        run_started = CHAIN_START + timedelta(minutes=15)
        automation = {
            "state": {"lastRunAtMs": self.epoch(run_started), "lastRunStatus": "ok"},
            "updatedAtMs": self.epoch(run_started + timedelta(seconds=155)),
        }
        self.assertEqual(ks_run_verdict(automation, CHAIN_START), "pass")

    def test_wait_while_run_unsettled(self):
        previous = CHAIN_START - timedelta(days=1)
        automation = {
            "state": {"lastRunAtMs": self.epoch(CHAIN_START + timedelta(minutes=15)), "lastRunStatus": "ok"},
            "updatedAtMs": self.epoch(previous),
        }
        self.assertEqual(ks_run_verdict(automation, CHAIN_START), "wait")

    def test_wait_on_previous_nights_run(self):
        previous = CHAIN_START - timedelta(days=1)
        automation = {
            "state": {"lastRunAtMs": self.epoch(previous), "lastRunStatus": "ok"},
            "updatedAtMs": self.epoch(previous + timedelta(seconds=155)),
        }
        self.assertEqual(ks_run_verdict(automation, CHAIN_START), "wait")

    def test_fail_on_fresh_error_run(self):
        run_started = CHAIN_START + timedelta(minutes=15)
        automation = {
            "state": {"lastRunAtMs": self.epoch(run_started), "lastRunStatus": "error"},
            "updatedAtMs": self.epoch(run_started + timedelta(seconds=30)),
        }
        self.assertEqual(ks_run_verdict(automation, CHAIN_START), "fail")

    def test_wait_without_run(self):
        self.assertEqual(ks_run_verdict({"state": {}}, CHAIN_START), "wait")


class TestKsScheduleGuard(unittest.TestCase):
    def test_passes_when_disabled(self):
        automation = {"enabled": False, "schedule": {"expr": "45 0 * * *", "tz": "Asia/Hong_Kong"}}
        self.assertIsNone(ks_schedule_guard(automation))

    def test_refuses_when_enabled(self):
        automation = {"enabled": True, "schedule": {"expr": "45 0 * * *", "tz": "Asia/Hong_Kong"}}
        with self.assertRaises(RuntimeError) as context:
            ks_schedule_guard(automation)
        self.assertIn("still enabled", str(context.exception))
        self.assertIn("45 0 * * *", str(context.exception))

    def test_refuses_when_enabled_unknown(self):
        with self.assertRaises(RuntimeError) as context:
            ks_schedule_guard({"schedule": {}})
        self.assertIn("still enabled", str(context.exception))


class TestKsNewestTriggeredRun(unittest.TestCase):
    TRIGGER_MS = int(datetime(2026, 12, 18, 0, 31, 0, tzinfo=HKT).timestamp() * 1000)

    def finished(self, run_at_ms: int, status: str = "ok") -> dict:
        return {"action": "finished", "runAtMs": run_at_ms, "status": status, "durationMs": 155000}

    def test_none_without_entries(self):
        self.assertIsNone(ks_newest_triggered_run([], self.TRIGGER_MS))

    def test_none_while_only_stale_runs(self):
        stale_ms = self.TRIGGER_MS - 86_400_000
        self.assertIsNone(ks_newest_triggered_run([self.finished(stale_ms)], self.TRIGGER_MS))

    def test_none_while_run_not_finished(self):
        started = {"action": "started", "runAtMs": self.TRIGGER_MS + 1000}
        self.assertIsNone(ks_newest_triggered_run([started], self.TRIGGER_MS))

    def test_none_without_run_at_ms(self):
        entry = {"action": "finished", "status": "ok"}
        self.assertIsNone(ks_newest_triggered_run([entry], self.TRIGGER_MS))

    def test_returns_new_finished_entry(self):
        fresh = self.finished(self.TRIGGER_MS + 5000)
        self.assertEqual(ks_newest_triggered_run([fresh], self.TRIGGER_MS), fresh)

    def test_ignores_stale_and_unfinished_entries(self):
        stale_ms = self.TRIGGER_MS - 86_400_000
        fresh = self.finished(self.TRIGGER_MS + 5000, status="error")
        started = {"action": "started", "runAtMs": self.TRIGGER_MS + 1000}
        self.assertEqual(
            ks_newest_triggered_run([started, fresh, self.finished(stale_ms)], self.TRIGGER_MS),
            fresh,
        )


class TestDraftsVerdict(unittest.TestCase):
    def test_pass_on_fresh_drafts(self):
        now_utc = datetime(2026, 12, 17, 16, 30, 0, tzinfo=timezone.utc)
        payload = {
            "day": "2026-12-17",
            "drafts": [{"id": 1}],
            "status": {"count": 1, "generated_at": "2026-12-17T16:15:10.906Z"},
        }
        self.assertEqual(drafts_verdict(payload, now_utc), "pass")

    def test_wait_on_empty_drafts(self):
        now_utc = datetime(2026, 12, 17, 16, 30, 0, tzinfo=timezone.utc)
        payload = {"day": "2026-12-17", "drafts": [], "status": {"count": 0, "generated_at": None}}
        self.assertEqual(drafts_verdict(payload, now_utc), "wait")

    def test_wait_on_stale_generation(self):
        now_utc = datetime(2026, 12, 17, 16, 30, 0, tzinfo=timezone.utc)
        payload = {
            "day": "2026-12-17",
            "drafts": [{"id": 1}],
            "status": {"count": 1, "generated_at": "2026-12-16T16:15:10.906Z"},
        }
        self.assertEqual(drafts_verdict(payload, now_utc), "wait")

    def test_wait_on_unparseable_timestamp(self):
        now_utc = datetime(2026, 12, 17, 16, 30, 0, tzinfo=timezone.utc)
        payload = {
            "day": "2026-12-17",
            "drafts": [{"id": 1}],
            "status": {"count": 1, "generated_at": "yesterday-ish"},
        }
        self.assertEqual(drafts_verdict(payload, now_utc), "wait")


class TestSummariesFreshPages(unittest.TestCase):
    def test_only_files_after_chain_start(self):
        with tempfile.TemporaryDirectory() as tmp:
            section = Path(tmp)
            fresh = section / "fresh.md"
            stale = section / "stale.md"
            fresh.write_text("fresh", encoding="utf-8")
            stale.write_text("stale", encoding="utf-8")
            cutoff = datetime.now(HKT) - timedelta(minutes=30)
            os.utime(fresh, (cutoff.timestamp() + 60, cutoff.timestamp() + 60))
            os.utime(stale, (cutoff.timestamp() - 60, cutoff.timestamp() - 60))
            found = summaries_fresh_pages(section, cutoff)
            self.assertEqual(found, [fresh])

    def test_empty_section(self):
        with tempfile.TemporaryDirectory() as tmp:
            self.assertEqual(summaries_fresh_pages(Path(tmp), datetime.now(HKT) - timedelta(days=1)), [])


class TestChatDayMarkers(unittest.TestCase):
    def test_present(self):
        with tempfile.TemporaryDirectory() as tmp:
            state_path = Path(tmp) / "state.json"
            state_path.write_text(
                json.dumps({"days": {"2026-12-17": {"chat.json": "archived"}}}),
                encoding="utf-8",
            )
            self.assertEqual(
                chat_day_markers(state_path, datetime(2026, 12, 17, tzinfo=HKT).date()),
                {"chat.json": "archived"},
            )

    def test_missing_day(self):
        with tempfile.TemporaryDirectory() as tmp:
            state_path = Path(tmp) / "state.json"
            state_path.write_text(json.dumps({"days": {}}), encoding="utf-8")
            self.assertIsNone(chat_day_markers(state_path, datetime(2026, 12, 17, tzinfo=HKT).date()))

    def test_missing_file(self):
        self.assertIsNone(chat_day_markers(Path("Z:/nope/state.json"), datetime(2026, 12, 17, tzinfo=HKT).date()))


class TestValidateModes(unittest.TestCase):
    def test_shadow_defaults_are_valid(self):
        validate_modes("verify", "verify", "skip", "trigger")

    def test_chat_trigger_is_valid(self):
        validate_modes("trigger", "verify", "skip", "trigger")

    def test_summaries_trigger_is_valid(self):
        validate_modes("verify", "verify", "trigger", "trigger")

    def test_unknown_mode_rejected(self):
        with self.assertRaises(ValueError):
            validate_modes("bogus", "verify", "skip", "trigger")

    def test_ks_trigger_is_valid(self):
        validate_modes("verify", "trigger", "skip", "trigger")

    def test_pa_verify_rejected(self):
        with self.assertRaises(ValueError):
            validate_modes("verify", "verify", "skip", "verify")


if __name__ == "__main__":
    unittest.main()
