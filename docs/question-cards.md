# Question Cards — answer seam (issue #161)

The answer path of the 問題卡 panel: the owner's answer leaves the hub and
the brain folds it, with a pollable per-question status in between. The
read seam (`GET /api/questions`, issue #160) and the UI (#162) live
elsewhere; the fold extension (hub-draft adjust + done ping) is ticket
#163. This file is the contract those tickets build on.

## Endpoints

| Method | Path | Purpose |
| --- | --- | --- |
| `POST` | `/api/questions/answer` | Submit an answer, start the one-shot gateway turn. 202 on accept; 400 bad path/answer; 404 question file not on the mount; 409 already submitted/processing; 422 malformed JSON shape; 503 gateway (`OPENCLAW_GATEWAY_TOKEN`) or mount (`ACTIVITY_QUESTIONS_DIR`) unconfigured. |
| `GET` | `/api/questions/answer/status/{*path}` | Per-question processing status. 404 when nothing was submitted for the path (spaces percent-encoded, e.g. `.../status/2026-12-26/question%201.md`). |

Submit body:

```json
{
  "question_path": "2026-12-26/question 1.md",
  "answer": "…the owner's text…",
  "project": "A486P008"
}
```

- `question_path` — exactly the card's `path` from `GET /api/questions`
  (brain-relative, `YYYY-MM-DD/<file>.md`). Validated: no leading slash,
  no `..`, no empty segments; the file must still exist on the read-only
  Question/ mount (a folded question refuses a resubmit with 404).
- `answer` — carried **verbatim** (byte-for-byte; never trimmed or
  normalized). Must not contain the close marker below.
- `project` — optional, passed through as given (卡 on the card's own
  項目 field is ignored; the owner's explicit choice wins).

Submit response: `202 {"question_path": "...", "state": "submitted"}`.

## Status model

`GET /api/questions/answer/status/{*path}` →

```json
{
  "question_path": "2026-12-26/question 1.md",
  "state": "submitted",
  "submitted_at": "2026-12-26T03:04:05.123456+00:00",
  "updated_at": "2026-12-26T03:04:06.789012+00:00",
  "detail": null
}
```

`state` walks `submitted → processing → done`, with `failed` as the honest
terminal state:

| state | meaning |
| --- | --- |
| `submitted` | accepted by the hub; the gateway turn has not started yet |
| `processing` | the gateway turn POST is in flight |
| `done` | the turn replied with the `QUESTION-CARD-FOLDED` marker |
| `failed` | gateway HTTP error, 40-minute timeout, a `QUESTION-CARD-FAILED <reason>` reply, or a reply without any end marker; `detail` says why (never carries the token) |

**Persistence choice: in-memory** (process-lifetime map in the hub). A hub
restart mid-turn resets the statuses — the card falls back to the folder
state (pending), while the gateway turn itself runs on unaffected.
Durability beyond that is deliberately not built (nice-to-have, waived for
#161). A path already `submitted`/`processing` refuses a second submit
with 409; `done`/`failed` paths may be resubmitted and the status resets.

## Payload contract — hub → gateway

Transport: `POST {base}/v1/chat/completions` on the gateway's
OpenAI-compatible HTTP surface, container-to-container on the devbox
podman network. No caddy path, no external surface.

- base url: `ACTIVITY_GATEWAY_URL`, default
  `http://openclaw-gateway:18789` (`server::answer::GATEWAY_BASE_URL`).
  The gateway rejects gateway-authenticated routes from sources inside
  its `gateway.trustedProxies` ranges (the whole devbox-shared podman
  network is in them), so the hub reaches the gateway over the dedicated
  `systemd-devbox-hub-gateway` network instead, where the gateway is
  aliased `openclaw-gateway-gw` and the call takes the direct bearer
  path: `ACTIVITY_GATEWAY_URL=http://openclaw-gateway-gw:18789`
  (applied wiring; see `docs/hub-applied/`).
- headers:
  - `Authorization: Bearer $OPENCLAW_GATEWAY_TOKEN` — the gateway auth
    token, read from the hub's quadlet env into memory only; never
    committed, never logged, never echoed into a response or failure
    detail.
  - `x-openclaw-session-key: agent:main:question-card-<n>` — a **per-submit
    session**: `<n>` is a monotonic counter seeded from the epoch in
    milliseconds on first use, so every submission attempt gets a session
    the gateway has never used, and a restarted hub seeds from the current
    time instead of re-handing a key an in-flight turn still holds. One-shot
    turns never share the interactive main session — that session's
    transcript had outgrown what one model call can survive, and the
    gateway's stall watchdog aborted every fold turn pinned to it
    (implementation decision, issue #170, superseding the #161
    main-session decision; `server::answer::QUESTION_CARD_SESSION_PREFIX`).
- body (OpenAI chat-completions envelope):

```json
{
  "model": "openclaw",
  "messages": [{ "role": "user", "content": "<turn prompt>" }]
}
```

The turn prompt (`server::answer::turn_prompt` is the single source of
truth) is one user message:

- `question_path: <path>` — the brain-relative question path.
- `project: <name>` or `project: (none given)`.
- the answer verbatim between the markers
  `<<<ANSWER-VERBATIM-161` … `ANSWER-VERBATIM-161>>>` (constants
  `ANSWER_OPEN_MARKER` / `ANSWER_CLOSE_MARKER`; submissions containing the
  close marker are rejected with 400 so the framing cannot be forged from
  the inside).
- the ordered instructions: read the brain's project-assistant skill via
  the brain server MCP (`http://openknowledge:3312/brain-mcp`, **Host
  header `localhost:3312`** — the brain server admits loopback Host
  headers only), plant the verbatim answer as a comment on
  `Question/<question_path>` FIRST, then fold per the skill's Workflow F
  (apply → knowledge → reply → resolve the thread → remove the question
  file by its exact name).
- the end marker: the reply's final line is
  `QUESTION-CARD-FOLDED <question_path>` on success or
  `QUESTION-CARD-FAILED <reason>` on failure. The hub reads these markers
  out of the completion to set `done` vs `failed` — a 200 without an end
  marker is a failure, not a silent done.

`server::answer::extract_verbatim_answer` parses the answer back out of a
prompt (the contract's parse half; used by the byte-exact round-trip
test).

## Gateway prerequisites (applied on the devbox, 2026-12-26)

1. `openclaw.json`: `gateway.http.endpoints.chatCompletions.enabled: true`
   — the OpenAI-compatible surface is disabled by default; this key
   hot-applies with no gateway restart (verified live; see
   `docs/hub-applied/`).
2. Hub quadlet env: `OPENCLAW_GATEWAY_TOKEN` appended to
   `/proj/activity-daemon/quadlets/activity-server.env` (chmod 600, never
   committed). The live hub picks it up on its next restart, which lands
   with the release image (Release PR merge — 隨階段末統一發佈).

## Testing

- Suite: `crates/server/tests/question_answers.rs` — router-level tests
  against a stub gateway (local axum server on an ephemeral port). Covers:
  the byte-exact verbatim round-trip + bearer/session headers (AC1/AC2),
  the submitted → processing → done walk (AC4), gateway HTTP failure,
  `QUESTION-CARD-FAILED` reply, marker-less reply, missing question file,
  503s for both unconfigured knobs, 409 duplicate submit, malformed
  submits.
- Module unit tests (`crates/server/src/answer.rs`): path validation,
  verbatim extraction, marker/reason parsing, truncation, state strings.
- The real gateway turn is validated by the live canary smoke
  (`docs/hub-applied/`), not by the suite.
