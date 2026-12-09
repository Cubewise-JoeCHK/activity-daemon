#!/usr/bin/env python3
"""Archive Teams chats into the hub media store.

Daily one-shot job (issue #111): for every chat returned by the Power
Automate list-chats trigger, fetch each day's messages from the get-chat
trigger and store them on the hub as
``PUT /ingest/media/chats/<YYYY-MM-DD>/<safe-chatid>.json``. Each document
holds the raw message array plus metadata (chatid, topic, date, fetch time).
A state file under ``CHAT_ARCHIVER_DATA`` marks completed chat-days so
re-runs only fill gaps; hub writes overwrite by filename, so replaying with
a lost state duplicates nothing.

Secrets: the Power Automate trigger URLs carry signature credentials and
arrive only via the environment (``LIST_CHATS_URL`` / ``GET_CHAT_URL``).
They are never logged; error rendering strips URLs by design.
"""
from __future__ import annotations

import hashlib
import json
import logging
import os
import re
import sys
import time
import urllib.error
import urllib.request
from dataclasses import dataclass
from datetime import date, datetime, timedelta, timezone
from pathlib import Path
from typing import Any, Callable

log = logging.getLogger("chat-archiver")

HONGKONG = timezone(timedelta(hours=8))
MEDIA_KIND = "chats"
STATE_FILENAME = "state.json"
STATE_VERSION = 1
FILENAME_STEM_MAX = 100
UNSAFE_FILENAME_CHARS = re.compile(r"[^A-Za-z0-9._-]")
FETCH_RETRIES = 3
RETRY_BACKOFF_SECONDS = 2.0
DEFAULT_HUB_URL = "http://127.0.0.1:8080"
DEFAULT_DATA_DIR = "/data"
DEFAULT_BACKFILL_START = "2026-11-01"
DEFAULT_DELAY_SECONDS = 0.5
DEFAULT_HTTP_TIMEOUT_SECONDS = 60.0


class ConfigError(RuntimeError):
    """Raised when required configuration is missing or malformed."""


class ChatInaccessibleError(RuntimeError):
    """The get-content trigger reported the chat as inaccessible (HTTP 502).

    Treated as a permanent per-chat property (e.g. InsufficientPrivileges):
    recorded as a "noaccess" marker and skipped on later runs, never
    counted as a run failure.
    """


@dataclass(frozen=True)
class Config:
    """Runtime configuration read from the environment (see docs/chat-archiver.md)."""

    list_chats_url: str
    get_chat_url: str
    hub_url: str
    hub_token: str | None
    data_dir: Path
    backfill_start: date
    delay_seconds: float
    http_timeout_seconds: float

    @staticmethod
    def from_env(env: dict[str, str]) -> "Config":
        """Build a Config from environment variables; raises ConfigError."""
        list_chats_url = env.get("LIST_CHATS_URL", "").strip()
        get_chat_url = env.get("GET_CHAT_URL", "").strip()
        if not list_chats_url.startswith(("http://", "https://")):
            raise ConfigError("LIST_CHATS_URL is missing or not an http(s) URL")
        if not get_chat_url.startswith(("http://", "https://")):
            raise ConfigError("GET_CHAT_URL is missing or not an http(s) URL")
        hub_url = (env.get("HUB_URL") or DEFAULT_HUB_URL).rstrip("/")
        hub_token = (env.get("HUB_TOKEN") or "").strip() or None
        data_dir = Path(env.get("CHAT_ARCHIVER_DATA") or DEFAULT_DATA_DIR)
        start_raw = (env.get("BACKFILL_START") or DEFAULT_BACKFILL_START).strip()
        try:
            backfill_start = date.fromisoformat(start_raw)
        except ValueError as error:
            raise ConfigError(f"BACKFILL_START must be YYYY-MM-DD, got {start_raw!r}") from error
        try:
            delay_seconds = float(env.get("CHAT_DELAY_SECONDS") or DEFAULT_DELAY_SECONDS)
            http_timeout_seconds = float(env.get("CHAT_HTTP_TIMEOUT_SECONDS") or DEFAULT_HTTP_TIMEOUT_SECONDS)
        except ValueError as error:
            raise ConfigError(f"CHAT_DELAY_SECONDS / CHAT_HTTP_TIMEOUT_SECONDS must be numbers: {error}") from error
        return Config(
            list_chats_url=list_chats_url,
            get_chat_url=get_chat_url,
            hub_url=hub_url,
            hub_token=hub_token,
            data_dir=data_dir,
            backfill_start=backfill_start,
            delay_seconds=delay_seconds,
            http_timeout_seconds=http_timeout_seconds,
        )


def hongkong_today() -> date:
    """Today's date on the owner's UTC+8 day boundary (Hong Kong has no DST)."""
    return datetime.now(HONGKONG).date()


def compute_backfill_dates(start: date, end: date) -> list[date]:
    """Inclusive ascending date range [start, end]; empty when start is after end."""
    if start > end:
        return []
    return [start + timedelta(days=offset) for offset in range((end - start).days + 1)]


def archive_filename(chatid: str) -> str:
    """Deterministic hub-safe filename for a chatid.

    Every character outside [A-Za-z0-9._-] becomes '_', the stem is capped,
    and a short sha256 suffix guards against sanitize collisions.
    """
    stem = UNSAFE_FILENAME_CHARS.sub("_", chatid)[:FILENAME_STEM_MAX] or "chat"
    digest = hashlib.sha256(chatid.encode("utf-8")).hexdigest()[:8]
    return f"{stem}.{digest}.json"


def fresh_state() -> dict[str, Any]:
    """An empty completion-state document."""
    return {"version": STATE_VERSION, "days": {}}


def load_state(path: Path) -> dict[str, Any]:
    """Load the completion-state file.

    A file present but unreadable is fatal (volume misconfiguration must
    stop the run); a corrupt file is kept aside as ``.bad-<ts>`` and the run
    continues with fresh state - safe because hub writes overwrite by name.
    """
    if not path.exists():
        return fresh_state()
    try:
        raw = path.read_text(encoding="utf-8")
    except OSError as error:
        raise RuntimeError(f"state file {path} is not readable: {error}") from error
    try:
        state = json.loads(raw)
        days = state["days"]
        if not isinstance(days, dict):
            raise KeyError("days must be an object")
        return {"version": STATE_VERSION, "days": days}
    except (ValueError, KeyError, TypeError) as error:
        backup = path.with_name(f"{path.name}.bad-{datetime.now(HONGKONG).strftime('%Y%m%dT%H%M%S')}")
        log.warning("state file %s is corrupt (%s); continuing with fresh state, old file kept as %s", path, error, backup.name)
        path.replace(backup)
        return fresh_state()


def save_state(path: Path, state: dict[str, Any]) -> None:
    """Persist state atomically via a sibling temp file and os.replace."""
    temp = path.with_name(f"{path.name}.tmp")
    temp.write_text(json.dumps(state, sort_keys=True, indent=1), encoding="utf-8")
    os.replace(temp, path)


def http_request(url: str, *, method: str, body: bytes | None, headers: dict[str, str], timeout: float) -> bytes:
    """Perform one HTTP request and return the raw response body; non-2xx raises."""
    request = urllib.request.Request(url, data=body, method=method, headers=headers)
    with urllib.request.urlopen(request, timeout=timeout) as response:
        return response.read()


def describe_request_error(error: Exception, include_body: bool = False) -> str:
    """Render a request failure for logging without echoing the request URL.

    Power Automate trigger URLs carry signature credentials, so the URL is
    never included; the optional response-body snippet is only enabled for
    hub calls, whose responses cannot contain secrets.
    """
    if isinstance(error, urllib.error.HTTPError):
        try:
            detail = f"HTTP {error.code} {error.reason}".strip()
            if include_body:
                snippet = error.read(200).decode("utf-8", "replace").strip()
                if snippet:
                    detail = f"{detail}: {snippet}"
        finally:
            error.close()
        return detail
    if isinstance(error, urllib.error.URLError):
        return f"network error: {error.reason}"
    return f"{type(error).__name__}: {error}"


def attempt_with_retries(
    action: str,
    call: Callable[[], Any],
    *,
    retries: int = FETCH_RETRIES,
    backoff_seconds: float = RETRY_BACKOFF_SECONDS,
    include_body_in_errors: bool = False,
    abort_on: tuple[type[Exception], ...] = (),
) -> tuple[Any, str | None]:
    """Run ``call`` up to 1 + ``retries`` times with exponential backoff.

    An exception matching ``abort_on`` re-raises immediately without
    retrying. Returns (result, None) on success or (None, rendered error)
    after the last attempt fails; each failed attempt is logged.
    """
    last_error = ""
    for attempt in range(1 + retries):
        if attempt:
            time.sleep(backoff_seconds * (2 ** (attempt - 1)))
        try:
            return call(), None
        except abort_on:
            raise
        except Exception as error:
            last_error = describe_request_error(error, include_body=include_body_in_errors)
            log.warning("%s attempt %d/%d failed: %s", action, attempt + 1, 1 + retries, last_error)
    return None, last_error


def fetch_chat_list(list_chats_url: str, timeout: float) -> list[dict[str, Any]]:
    """Fetch every chat from the list-chats trigger (GET).

    Validates the documented {"data": {"value": [...]}} shape and drops
    entries without a usable id; raises RuntimeError after retries or on a
    shape mismatch.
    """
    payload, error = attempt_with_retries(
        "list chats",
        lambda: json.loads(
            http_request(
                list_chats_url,
                method="GET",
                body=None,
                headers={},
                timeout=timeout,
            )
        ),
    )
    if error:
        raise RuntimeError(f"listing chats failed after retries: {error}")
    value = payload.get("data", {}).get("value") if isinstance(payload, dict) else None
    if not isinstance(value, list):
        raise RuntimeError("unexpected list-chats response shape: data.value is missing or not a list")
    chats = []
    for entry in value:
        if isinstance(entry, dict) and isinstance(entry.get("id"), str) and entry["id"].strip():
            chats.append(entry)
        else:
            log.warning("dropping malformed chat entry from list response")
    return chats


def fetch_chat_messages(get_chat_url: str, chatid: str, day: date, timeout: float) -> list[Any]:
    """Fetch one chat's messages for one day from the get-chat trigger.

    Body {"date": "YYYY-MM-DD", "chatid": ...}; the documented response is
    {"data": [<Graph messages>]} with an empty array on a message-less day.
    HTTP 502 raises ChatInaccessibleError immediately (no retry); anything
    else raises RuntimeError after retries or on a shape mismatch.
    """
    body = json.dumps({"date": day.isoformat(), "chatid": chatid}).encode("utf-8")

    def fetch() -> Any:
        try:
            return json.loads(
                http_request(
                    get_chat_url,
                    method="POST",
                    body=body,
                    headers={"Content-Type": "application/json"},
                    timeout=timeout,
                )
            )
        except urllib.error.HTTPError as error:
            if error.code == 502:
                error.close()
                raise ChatInaccessibleError("get-content reported the chat inaccessible (HTTP 502 NoResponse)") from error
            raise

    payload, error = attempt_with_retries(
        f"get chat {chatid} {day.isoformat()}",
        fetch,
        abort_on=(ChatInaccessibleError,),
    )
    if error:
        raise RuntimeError(f"fetching chat {chatid} for {day.isoformat()} failed after retries: {error}")
    data = payload.get("data") if isinstance(payload, dict) else None
    if not isinstance(data, list):
        raise RuntimeError(f"unexpected get-chat response shape for {chatid} {day.isoformat()}")
    return data


def upload_archive(config: Config, day: date, filename: str, document: dict[str, Any]) -> str:
    """PUT one chat archive document to the hub; returns the hub's stored path.

    The body is hashed into X-SHA256 so the hub verifies integrity on
    arrival; overwriting the same filename is the idempotency contract.
    """
    body = json.dumps(document, ensure_ascii=False).encode("utf-8")
    headers = {
        "Content-Type": "application/json",
        "X-SHA256": hashlib.sha256(body).hexdigest(),
    }
    if config.hub_token:
        headers["X-Activity-Token"] = config.hub_token
    url = f"{config.hub_url}/ingest/media/{MEDIA_KIND}/{day.isoformat()}/{filename}"
    response, error = attempt_with_retries(
        f"upload {filename} {day.isoformat()}",
        lambda: http_request(url, method="PUT", body=body, headers=headers, timeout=config.http_timeout_seconds),
        include_body_in_errors=True,
    )
    if error:
        raise RuntimeError(f"uploading {filename} for {day.isoformat()} failed after retries: {error}")
    try:
        stored = json.loads(response).get("stored", "?")
    except ValueError:
        stored = "?"
    return str(stored)


def run_archive(config: Config) -> int:
    """Run one archive pass over the backfill window; returns the exit code.

    Exit 0 when every chat-day ended archived/empty/skipped, 1 when some
    chat-days failed (others still processed), 2 on fatal errors (raised).
    """
    config.data_dir.mkdir(parents=True, exist_ok=True)
    state_path = config.data_dir / STATE_FILENAME
    state = load_state(state_path)
    end_day = hongkong_today() - timedelta(days=1)
    days = compute_backfill_dates(config.backfill_start, end_day)
    chats = fetch_chat_list(config.list_chats_url, config.http_timeout_seconds)
    log.info(
        "run start: %d chats over %d days (%s .. %s), state at %s",
        len(chats),
        len(days),
        days[0].isoformat() if days else "-",
        days[-1].isoformat() if days else "-",
        state_path,
    )
    uploaded = empty = noaccess = skipped = 0
    failures: list[str] = []
    for chat in chats:
        chatid = chat["id"]
        filename = archive_filename(chatid)
        for day in days:
            day_key = day.isoformat()
            day_state = state["days"].setdefault(day_key, {})
            if filename in day_state:
                skipped += 1
                continue
            if config.delay_seconds > 0:
                time.sleep(config.delay_seconds)
            try:
                messages = fetch_chat_messages(config.get_chat_url, chatid, day, config.http_timeout_seconds)
            except ChatInaccessibleError:
                day_state[filename] = "noaccess"
                noaccess += 1
                save_state(state_path, state)
                log.info("skipped (no access): %s %s", chatid, day_key)
                continue
            except RuntimeError as error:
                failures.append(f"{chatid} {day_key}: {error}")
                log.error("%s", error)
                continue
            if not messages:
                day_state[filename] = "empty"
                empty += 1
            else:
                document = {
                    "chatid": chatid,
                    "topic": chat.get("topic"),
                    "date": day_key,
                    "fetched_at": datetime.now(HONGKONG).isoformat(timespec="seconds"),
                    "data": messages,
                }
                try:
                    stored = upload_archive(config, day, filename, document)
                except RuntimeError as error:
                    failures.append(f"{chatid} {day_key}: {error}")
                    log.error("%s", error)
                    continue
                day_state[filename] = "archived"
                uploaded += 1
                log.info("archived %s -> %s", filename, stored)
            save_state(state_path, state)
    log.info(
        "run complete: uploaded=%d empty=%d noaccess=%d skipped=%d failed=%d",
        uploaded,
        empty,
        noaccess,
        skipped,
        len(failures),
    )
    for failure in failures:
        log.error("failed chat-day: %s", failure)
    return 1 if failures else 0


def main() -> int:
    """Entry point: configure logging, read env, run one archive pass."""
    logging.basicConfig(level=logging.INFO, format="%(asctime)s %(levelname)s %(message)s")
    try:
        config = Config.from_env(dict(os.environ))
    except ConfigError as error:
        log.error("configuration error: %s", error)
        return 2
    try:
        return run_archive(config)
    except (RuntimeError, OSError) as error:
        log.error("fatal: %s", error)
        return 2


if __name__ == "__main__":
    sys.exit(main())
