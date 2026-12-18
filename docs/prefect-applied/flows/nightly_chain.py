"""Nightly chain flow for the activity-daemon devbox (prefect-phase1, #146).

Runs the five nightly legs in order as thin shell steps on the host worker:

1. compile check        poll GET /api/timesheet/draft until yesterday's drafts exist
2. chat archive         chat-archiver systemd unit (verify or trigger)
3. knowledge secretary  openclaw-gateway automation edcfd0b7 (verify or trigger)
4. summaries            ~/.local/bin/summaries_daily.py (verify, trigger or skip)
5. project-assistant    ~/.local/bin/project-assistant-daily.sh live (trigger)

Step modes: "verify" waits for the legacy trigger's own run that night and
checks its outcome, "trigger" invokes the leg from the flow (cutover -
issue #147), "skip" records an explicit configuration skip. The deployed
defaults are the shadow posture: verify where a legacy trigger stays in
place, trigger for project-assistant whose legacy timer is already
disabled, skip for summaries - the producer is wired (issue #150) but the
leg stays off until a manual backfill succeeds. Wiring details:
docs/prefect-applied/wiring.md.
"""

from __future__ import annotations

import json
import os
import subprocess
import time
from datetime import date, datetime, timedelta, timezone
from pathlib import Path
from zoneinfo import ZoneInfo

import httpx
from prefect import flow, get_run_logger, task

HKT = ZoneInfo("Asia/Hong_Kong")

HUB_BASE_URL = "http://127.0.0.1:8080"
COMPILE_POLL_INTERVAL_SECONDS = 300
COMPILE_WAIT_BUDGET_SECONDS = 30 * 60
COMPILE_FRESH_WINDOW = timedelta(hours=6)

VERIFY_POLL_INTERVAL_SECONDS = 60
VERIFY_WAIT_BUDGET_SECONDS = 60 * 60
LEGACY_RUN_GRACE = timedelta(minutes=10)

TRIGGER = "trigger"
VERIFY = "verify"
SKIP = "skip"

CHAT_ARCHIVER_UNIT = "chat-archiver.service"
CHAT_ARCHIVER_TIMER = "chat-archiver.timer"
CHAT_ARCHIVER_STATE = Path.home() / "chat-archiver-data" / "state.json"

GATEWAY_CONTAINER = "openclaw-gateway"
KS_AUTOMATION_ID = "edcfd0b7-64ac-4d2f-b010-73f659f484df"

BRAIN_DIR = Path("/srv/openknowledge/brain")
SUMMARIES_SECTION = "Meeting & Conversation"

SUMMARIES_PRODUCER = Path.home() / ".local" / "bin" / "summaries_daily.py"
SUMMARIES_TRIGGER_TIMEOUT_SECONDS = 2 * 60 * 60

PROJECT_ASSISTANT_RUNNER = Path.home() / ".local" / "bin" / "project-assistant-daily.sh"
PROJECT_ASSISTANT_TIMEOUT_SECONDS = 3 * 60 * 60


def hkt_now() -> datetime:
    return datetime.now(HKT)


def yesterday_in_hkt(now: datetime) -> date:
    return (now - timedelta(days=1)).date()


def run_command(
    command: list[str], timeout_seconds: float | None = None
) -> subprocess.CompletedProcess[str]:
    env = dict(os.environ, LC_ALL="C", TZ="Asia/Hong_Kong")
    return subprocess.run(
        command,
        capture_output=True,
        text=True,
        timeout=timeout_seconds,
        env=env,
        check=False,
    )


def parse_systemd_timestamp(value: str) -> datetime | None:
    parts = value.split()
    if len(parts) < 3:
        return None
    try:
        naive = datetime.strptime(f"{parts[1]} {parts[2]}", "%Y-%m-%d %H:%M:%S")
    except ValueError:
        return None
    return naive.replace(tzinfo=HKT)


def read_unit_properties(unit: str, properties: list[str]) -> dict[str, str]:
    result = run_command(
        ["systemctl", "--user", "show", unit, *[f"--property={name}" for name in properties]]
    )
    if result.returncode != 0:
        raise RuntimeError(f"systemctl show {unit} failed: {result.stderr.strip()}")
    props: dict[str, str] = {}
    for line in result.stdout.splitlines():
        key, sep, value = line.partition("=")
        if sep:
            props[key] = value
    return props


def chat_run_verdict(props: dict[str, str], chain_start: datetime) -> str:
    if props.get("ActiveState") in {"active", "activating", "reloading"}:
        return "wait"
    exit_at = parse_systemd_timestamp(props.get("ExecMainExitTimestamp", ""))
    if exit_at is None or exit_at < chain_start - LEGACY_RUN_GRACE:
        return "wait"
    if props.get("ExecMainStatus") == "0" and props.get("Result") == "success":
        return "pass"
    return "fail"


def ks_run_verdict(automation: dict, chain_start: datetime) -> str:
    state = automation.get("state", {})
    last_run_ms = state.get("lastRunAtMs")
    updated_ms = automation.get("updatedAtMs")
    if not isinstance(last_run_ms, (int, float)):
        return "wait"
    last_run = datetime.fromtimestamp(last_run_ms / 1000, tz=timezone.utc).astimezone(HKT)
    if last_run < chain_start - LEGACY_RUN_GRACE:
        return "wait"
    if state.get("lastRunStatus") == "ok" and isinstance(updated_ms, (int, float)) and updated_ms >= last_run_ms:
        return "pass"
    if state.get("lastRunStatus") == "error" and isinstance(updated_ms, (int, float)) and updated_ms >= last_run_ms:
        return "fail"
    return "wait"


def drafts_verdict(payload: dict, now_utc: datetime) -> str:
    status = payload.get("status") or {}
    drafts = payload.get("drafts") or []
    generated_at = status.get("generated_at")
    if not drafts or not generated_at:
        return "wait"
    try:
        generated = datetime.fromisoformat(generated_at)
    except ValueError:
        return "wait"
    if now_utc - generated > COMPILE_FRESH_WINDOW:
        return "wait"
    return "pass"


def summaries_fresh_pages(section_dir: Path, chain_start: datetime) -> list[Path]:
    fresh: list[Path] = []
    for page in section_dir.rglob("*.md"):
        try:
            if page.stat().st_mtime > chain_start.timestamp():
                fresh.append(page)
        except OSError:
            continue
    return fresh


def chat_day_markers(state_path: Path, day: date) -> dict[str, str] | None:
    try:
        payload = json.loads(state_path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return None
    marker = payload.get("days", {}).get(day.isoformat())
    return marker if isinstance(marker, dict) else None


def fetch_ks_automation() -> dict:
    result = run_command(
        [
            "podman",
            "exec",
            GATEWAY_CONTAINER,
            "node",
            "dist/index.js",
            "automations",
            "get",
            KS_AUTOMATION_ID,
        ],
        timeout_seconds=60,
    )
    if result.returncode != 0:
        raise RuntimeError(f"automations get failed: {result.stderr.strip()}")
    return json.loads(result.stdout)


def fetch_ks_run_history() -> list[dict]:
    result = run_command(
        [
            "podman",
            "exec",
            GATEWAY_CONTAINER,
            "node",
            "dist/index.js",
            "automations",
            "runs",
            "--id",
            KS_AUTOMATION_ID,
            "--limit",
            "10",
            "--sort",
            "desc",
        ],
        timeout_seconds=60,
    )
    if result.returncode != 0:
        raise RuntimeError(f"automations runs failed: {result.stderr.strip()}")
    return json.loads(result.stdout).get("entries", [])


def ks_schedule_guard(automation: dict) -> None:
    if automation.get("enabled") is False:
        return
    schedule = automation.get("schedule") or {}
    raise RuntimeError(
        f"knowledge secretary automation {KS_AUTOMATION_ID} is still enabled "
        f"(cron {schedule.get('expr', 'unknown')} in {schedule.get('tz', 'unknown')}) - "
        "disabling it is issue #147; trigger mode would duplicate tonight's run"
    )


def ks_newest_triggered_run(entries: list[dict], trigger_ms: int) -> dict | None:
    for entry in entries:
        if entry.get("action") != "finished":
            continue
        run_at_ms = entry.get("runAtMs")
        if isinstance(run_at_ms, (int, float)) and run_at_ms >= trigger_ms:
            return entry
    return None


def trigger_and_wait_for_ks(logger) -> str:
    ks_schedule_guard(fetch_ks_automation())
    trigger_ms = int(time.time() * 1000)
    queued = run_command(
        [
            "podman",
            "exec",
            GATEWAY_CONTAINER,
            "node",
            "dist/index.js",
            "automations",
            "run",
            KS_AUTOMATION_ID,
        ],
        timeout_seconds=60,
    )
    if queued.returncode != 0:
        raise RuntimeError(f"automations run failed: {queued.stderr.strip()}")
    logger.info(
        "knowledge secretary run requested (automations run exit=0, output=%s)",
        queued.stdout.strip()[:500],
    )
    budget_end = time.monotonic() + VERIFY_WAIT_BUDGET_SECONDS
    while True:
        finished = ks_newest_triggered_run(fetch_ks_run_history(), trigger_ms)
        if finished is None:
            logger.info("knowledge secretary manual run not yet finished in run history")
        elif finished.get("status") == "ok":
            return (
                "knowledge secretary manual run ok "
                f"(durationMs={finished.get('durationMs')})"
            )
        else:
            raise RuntimeError(
                "knowledge secretary manual run finished with "
                f"status={finished.get('status')!r} "
                f"completionStatus={finished.get('completionStatus')!r} "
                f"error={finished.get('error')!r}"
            )
        if time.monotonic() >= budget_end:
            raise RuntimeError(
                f"knowledge secretary manual run produced no finished history entry "
                f"within {VERIFY_WAIT_BUDGET_SECONDS // 60} minutes"
            )
        time.sleep(VERIFY_POLL_INTERVAL_SECONDS)


def validate_modes(
    chat_archive_mode: str,
    knowledge_secretary_mode: str,
    summaries_mode: str,
    project_assistant_mode: str,
) -> None:
    allowed_by_name = {
        "chat_archive_mode": {VERIFY, TRIGGER, SKIP},
        "knowledge_secretary_mode": {VERIFY, TRIGGER, SKIP},
        "summaries_mode": {VERIFY, TRIGGER, SKIP},
        "project_assistant_mode": {TRIGGER, SKIP},
    }
    modes_by_name = {
        "chat_archive_mode": chat_archive_mode,
        "knowledge_secretary_mode": knowledge_secretary_mode,
        "summaries_mode": summaries_mode,
        "project_assistant_mode": project_assistant_mode,
    }
    for name, mode in modes_by_name.items():
        if mode not in allowed_by_name[name]:
            raise ValueError(
                f"{name}={mode!r} is not one of {sorted(allowed_by_name[name])} "
                "- see docs/prefect-applied/wiring.md"
            )


@task(
    name="compile-check",
    retries=2,
    retry_delay_seconds=300,
    timeout_seconds=COMPILE_WAIT_BUDGET_SECONDS + 600,
)
def verify_compiled_drafts() -> str:
    logger = get_run_logger()
    target = yesterday_in_hkt(hkt_now())
    budget_end = time.monotonic() + COMPILE_WAIT_BUDGET_SECONDS
    while True:
        response = httpx.get(
            f"{HUB_BASE_URL}/api/timesheet/draft",
            params={"date": target.isoformat()},
            timeout=15,
        )
        response.raise_for_status()
        verdict = drafts_verdict(response.json(), datetime.now(timezone.utc))
        logger.info("compile check %s: %s", target, verdict)
        if verdict == "pass":
            return f"hub compiled fresh drafts for {target}"
        if time.monotonic() >= budget_end:
            raise RuntimeError(
                f"hub daily_compile produced no fresh drafts for {target} "
                f"within {COMPILE_WAIT_BUDGET_SECONDS // 60} minutes"
            )
        time.sleep(COMPILE_POLL_INTERVAL_SECONDS)


def wait_for_chat_archiver(
    chain_start: datetime, target: date, logger
) -> str:
    budget_end = time.monotonic() + VERIFY_WAIT_BUDGET_SECONDS
    while True:
        props = read_unit_properties(
            CHAT_ARCHIVER_UNIT,
            ["ActiveState", "Result", "ExecMainStatus", "ExecMainExitTimestamp"],
        )
        verdict = chat_run_verdict(props, chain_start)
        logger.info(
            "chat-archiver %s: %s (ActiveState=%s ExecMainStatus=%s)",
            target,
            verdict,
            props.get("ActiveState"),
            props.get("ExecMainStatus"),
        )
        if verdict == "pass":
            if chat_day_markers(CHAT_ARCHIVER_STATE, target) is None:
                logger.warning(
                    "no state.json markers for %s (a night with no chats listed?)",
                    target,
                )
            return f"chat-archiver run for {target} exited 0"
        if verdict == "fail":
            raise RuntimeError(
                f"chat-archiver run for {target} failed "
                f"(ExecMainStatus={props.get('ExecMainStatus')}, Result={props.get('Result')})"
            )
        if time.monotonic() >= budget_end:
            raise RuntimeError(
                f"no completed chat-archiver run for {target} "
                f"within {VERIFY_WAIT_BUDGET_SECONDS // 60} minutes"
            )
        time.sleep(VERIFY_POLL_INTERVAL_SECONDS)


@task(
    name="chat-archive",
    retries=2,
    retry_delay_seconds=300,
    timeout_seconds=VERIFY_WAIT_BUDGET_SECONDS + 600,
)
def chat_archive_step(chain_start: datetime, mode: str) -> str:
    logger = get_run_logger()
    target = yesterday_in_hkt(hkt_now())
    if mode == SKIP:
        logger.info("chat archive skipped by configuration")
        return "skipped"
    if mode == TRIGGER:
        enabled = run_command(["systemctl", "--user", "is-enabled", CHAT_ARCHIVER_TIMER])
        if enabled.stdout.strip() != "disabled":
            raise RuntimeError(
                f"chat-archiver.timer is {enabled.stdout.strip() or 'unknown'}, not disabled - "
                "disabling it is issue #147; trigger mode would duplicate tonight's run"
            )
        started = run_command(["systemctl", "--user", "start", CHAT_ARCHIVER_UNIT])
        if started.returncode != 0:
            raise RuntimeError(f"failed to start chat-archiver: {started.stderr.strip()}")
    return wait_for_chat_archiver(chain_start, target, logger)


@task(
    name="knowledge-secretary",
    retries=2,
    retry_delay_seconds=300,
    timeout_seconds=VERIFY_WAIT_BUDGET_SECONDS + 600,
)
def knowledge_secretary_step(chain_start: datetime, mode: str) -> str:
    logger = get_run_logger()
    if mode == SKIP:
        logger.info("knowledge secretary skipped by configuration")
        return "skipped"
    if mode == TRIGGER:
        return trigger_and_wait_for_ks(logger)
    budget_end = time.monotonic() + VERIFY_WAIT_BUDGET_SECONDS
    while True:
        automation = fetch_ks_automation()
        state = automation.get("state", {})
        verdict = ks_run_verdict(automation, chain_start)
        logger.info(
            "knowledge secretary: %s (lastRunStatus=%s lastDurationMs=%s)",
            verdict,
            state.get("lastRunStatus"),
            state.get("lastDurationMs"),
        )
        if verdict == "pass":
            return "knowledge secretary automation ok"
        if verdict == "fail":
            raise RuntimeError(
                f"knowledge secretary automation reported "
                f"lastRunStatus={state.get('lastRunStatus')!r}"
            )
        if time.monotonic() >= budget_end:
            raise RuntimeError(
                f"no fresh knowledge secretary run within "
                f"{VERIFY_WAIT_BUDGET_SECONDS // 60} minutes"
            )
        time.sleep(VERIFY_POLL_INTERVAL_SECONDS)


@task(
    name="summaries",
    retries=2,
    retry_delay_seconds=300,
    # Verify mode polls within VERIFY_WAIT_BUDGET; trigger mode runs the
    # producer script whose own internal deadline stays inside the cap.
    timeout_seconds=max(VERIFY_WAIT_BUDGET_SECONDS, SUMMARIES_TRIGGER_TIMEOUT_SECONDS) + 600,
)
def summaries_step(chain_start: datetime, mode: str) -> str:
    logger = get_run_logger()
    if mode == SKIP:
        logger.info(
            "summaries skipped by configuration: producer is wired (issue #150) "
            "but the leg stays off until the manual backfill succeeds "
            "(docs/prefect-applied/wiring.md)"
        )
        return "skipped"
    if mode == TRIGGER:
        if not SUMMARIES_PRODUCER.is_file():
            raise RuntimeError(f"summaries producer missing: {SUMMARIES_PRODUCER}")
        logger.info("running summaries producer %s", SUMMARIES_PRODUCER)
        result = run_command(
            [str(SUMMARIES_PRODUCER)],
            timeout_seconds=SUMMARIES_TRIGGER_TIMEOUT_SECONDS,
        )
        logger.info("summaries_daily.py exit=%s", result.returncode)
        if result.returncode == 0:
            return "summaries producer completed the day's plan"
        detail = (result.stderr or result.stdout).strip()[-2000:]
        if result.returncode == 3:
            raise RuntimeError(f"summaries producer left turns unfinished (exit 3): {detail}")
        if result.returncode == 4:
            raise RuntimeError(f"summaries producer reported a failure (exit 4): {detail}")
        raise RuntimeError(f"summaries_daily.py exited {result.returncode}: {detail}")
    section_dir = BRAIN_DIR / SUMMARIES_SECTION
    if not section_dir.is_dir():
        raise RuntimeError(f"brain section missing: {section_dir}")
    target = yesterday_in_hkt(hkt_now())
    budget_end = time.monotonic() + VERIFY_WAIT_BUDGET_SECONDS
    while True:
        fresh = summaries_fresh_pages(section_dir, chain_start)
        if fresh:
            sample = ", ".join(str(page) for page in fresh[:10])
            logger.info("summary pages written since chain start: %s", sample)
            return f"{len(fresh)} summary pages appeared during the chain window"
        chats_page = section_dir / "chats" / str(target.year) / str(target.month) / f"{target.isoformat()}.md"
        logger.info(
            "summaries: no pages modified since chain start yet (chats page for %s exists: %s)",
            target,
            chats_page.is_file(),
        )
        if time.monotonic() >= budget_end:
            raise RuntimeError(
                f"no summary pages appeared within {VERIFY_WAIT_BUDGET_SECONDS // 60} minutes "
                "(no nightly producer is wired; see docs/prefect-applied/wiring.md)"
            )
        time.sleep(VERIFY_POLL_INTERVAL_SECONDS)


@task(
    name="project-assistant",
    # The runner supervises its own attempts internally (3 x 45 min);
    # step-level retries would each re-run the whole supervision (worst
    # ~9 h). A failed night is surfaced for the next 00:30 run instead
    # (owner-confirmed 2026-12-18, after the shiny-mamba night).
    retries=0,
    retry_delay_seconds=300,
    timeout_seconds=PROJECT_ASSISTANT_TIMEOUT_SECONDS + 600,
)
def project_assistant_step(mode: str) -> str:
    logger = get_run_logger()
    if mode == SKIP:
        logger.info("project-assistant skipped by configuration")
        return "skipped"
    if mode == VERIFY:
        raise RuntimeError(
            "project-assistant has no legacy trigger (its timer is disabled); use trigger mode"
        )
    if not PROJECT_ASSISTANT_RUNNER.is_file():
        raise RuntimeError(f"runner missing: {PROJECT_ASSISTANT_RUNNER}")
    logger.info(
        "starting project-assistant live run (agent logs under %s)",
        Path.home() / ".local" / "state" / "project-assistant",
    )
    result = run_command(
        [str(PROJECT_ASSISTANT_RUNNER), "live"],
        timeout_seconds=PROJECT_ASSISTANT_TIMEOUT_SECONDS,
    )
    logger.info("project-assistant-daily.sh exit=%s", result.returncode)
    if result.returncode == 0:
        return "project-assistant run finished (DONE)"
    detail = (result.stderr or result.stdout).strip()[-2000:]
    if result.returncode == 3:
        raise RuntimeError(f"project-assistant run unfinished after every attempt (exit 3): {detail}")
    if result.returncode == 4:
        raise RuntimeError(f"project-assistant agent reported a failure (exit 4): {detail}")
    raise RuntimeError(f"project-assistant-daily.sh exited {result.returncode}: {detail}")


@task(name="wiring-check")
def run_wiring_checks() -> str:
    logger = get_run_logger()
    target = yesterday_in_hkt(hkt_now())
    failures: list[str] = []

    try:
        response = httpx.get(
            f"{HUB_BASE_URL}/api/timesheet/draft",
            params={"date": target.isoformat()},
            timeout=15,
        )
        response.raise_for_status()
        payload = response.json()
        status = payload.get("status") or {}
        logger.info(
            "[compile] endpoint ok: day=%s count=%s generated_at=%s (verdict=%s)",
            payload.get("day"),
            status.get("count"),
            status.get("generated_at"),
            drafts_verdict(payload, datetime.now(timezone.utc)),
        )
    except Exception as error:
        failures.append(f"compile: {error}")

    try:
        timer_active = run_command(["systemctl", "--user", "is-active", CHAT_ARCHIVER_TIMER])
        props = read_unit_properties(
            CHAT_ARCHIVER_UNIT,
            ["ActiveState", "Result", "ExecMainStatus", "ExecMainExitTimestamp"],
        )
        markers = chat_day_markers(CHAT_ARCHIVER_STATE, target)
        logger.info(
            "[chat] timer active=%s unit ActiveState=%s last exit status=%s at %s; "
            "state markers for %s present=%s",
            timer_active.stdout.strip(),
            props.get("ActiveState"),
            props.get("ExecMainStatus"),
            props.get("ExecMainExitTimestamp"),
            target,
            markers is not None,
        )
    except Exception as error:
        failures.append(f"chat: {error}")

    try:
        automation = fetch_ks_automation()
        state = automation.get("state", {})
        history = fetch_ks_run_history()
        newest = history[0] if history else {}
        logger.info(
            "[ks] enabled=%s schedule=%s %s lastRunStatus=%s lastDurationMs=%s "
            "newest history entry: action=%s status=%s runAtIso=%s",
            automation.get("enabled"),
            automation.get("schedule", {}).get("expr"),
            automation.get("schedule", {}).get("tz"),
            state.get("lastRunStatus"),
            state.get("lastDurationMs"),
            newest.get("action"),
            newest.get("status"),
            newest.get("runAtIso"),
        )
    except Exception as error:
        failures.append(f"ks: {error}")

    section_dir = BRAIN_DIR / SUMMARIES_SECTION
    if section_dir.is_dir():
        fresh = summaries_fresh_pages(section_dir, hkt_now() - timedelta(minutes=1440))
        producer_state = "present" if SUMMARIES_PRODUCER.is_file() else "missing"
        logger.info(
            "[summaries] section exists; producer %s (%s); leg deployed default: skip "
            "(%d files touched in the last 24h; see docs/prefect-applied/wiring.md)",
            producer_state,
            SUMMARIES_PRODUCER,
            len(fresh),
        )
    else:
        failures.append(f"summaries: brain section missing: {section_dir}")

    if PROJECT_ASSISTANT_RUNNER.is_file():
        timer_state = run_command(["systemctl", "--user", "is-enabled", "project-assistant.timer"])
        logger.info(
            "[pa] runner present (%s); legacy timer state=%s (disabled is expected; "
            "trigger mode runs it from the flow)",
            PROJECT_ASSISTANT_RUNNER,
            timer_state.stdout.strip() or timer_state.stderr.strip(),
        )
    else:
        failures.append(f"pa: runner missing: {PROJECT_ASSISTANT_RUNNER}")

    if failures:
        raise RuntimeError("wiring checks failed: " + "; ".join(failures))
    return "all wiring checks passed"


@flow(name="nightly-chain")
def nightly_chain(
    dry: bool = False,
    chat_archive_mode: str = VERIFY,
    knowledge_secretary_mode: str = VERIFY,
    summaries_mode: str = SKIP,
    project_assistant_mode: str = TRIGGER,
) -> None:
    """Run the nightly chain in the shadow posture (docs/prefect-applied/wiring.md)."""
    logger = get_run_logger()
    validate_modes(
        chat_archive_mode, knowledge_secretary_mode, summaries_mode, project_assistant_mode
    )
    if dry:
        logger.info("dry run: wiring checks only, no waits, no triggers")
        run_wiring_checks()
        return
    chain_start = hkt_now()
    logger.info(
        "nightly chain starting (chat=%s ks=%s summaries=%s pa=%s)",
        chat_archive_mode,
        knowledge_secretary_mode,
        summaries_mode,
        project_assistant_mode,
    )
    verify_compiled_drafts()
    chat_archive_step(chain_start=chain_start, mode=chat_archive_mode)
    knowledge_secretary_step(chain_start=chain_start, mode=knowledge_secretary_mode)
    summaries_step(chain_start=chain_start, mode=summaries_mode)
    project_assistant_step(mode=project_assistant_mode)
    logger.info("nightly chain complete")
