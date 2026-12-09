# chat-archiver (issue #111)

Daily one-shot container on the WSL hub box: pulls every Teams chat
day-by-day through two Power Automate manual triggers and archives each
chat-day as JSON into the hub media store.

## Data flow

1. `GET {LIST_CHATS_URL}` → `{"data": {"value": [{id, topic?,
   createdDateTime, lastUpdatedDateTime}, ...]}}`
2. For each chat × each missing day: `POST {GET_CHAT_URL}` with
   `{"date": "YYYY-MM-DD", "chatid": ...}` → `{"data": [<Graph messages>]}`.
   An empty day is `{"data": []}` (HTTP 200); HTTP 502 (no body) marks the
   chat as no-access (see State and skip semantics).
3. Non-empty days are uploaded to the hub's existing ingest API:
   `PUT {HUB_URL}/ingest/media/chats/<YYYY-MM-DD>/<archive-filename>` -
   same filename overwrites, which is the idempotency contract.

Each stored document holds the raw message array plus metadata:

```json
{"chatid": "...", "topic": "...", "date": "2026-12-08", "fetched_at": "2026-12-09T00:30:12+08:00", "data": [...]}
```

Archive filename: `<sanitized-chatid>.<sha256-8>.json` - every character
outside `[A-Za-z0-9._-]` becomes `_`, the stem is capped at 100 chars, and
the sha256 prefix (8 hex chars of the original chatid) guards against
sanitize collisions. The hub only accepts `[A-Za-z0-9._-]` filenames.

## Schedule and window

- systemd user timer `chat-archiver.timer`: daily 00:30 Asia/Hong_Kong
  (`OnCalendar=*-*-* 00:30:00 Asia/Hong_Kong` - explicit timezone in the
  spec; the `Timezone=` timer key is not supported by systemd 255).
  `Persistent=true` catches up a missed run after downtime.
- "Yesterday" is computed on a fixed UTC+8 offset (Hong Kong has no DST).
- Backfill window: `BACKFILL_START` (default `2026-11-01`) through
  yesterday. Every run re-scans the window and fills any gaps.

## State and skip semantics

`state.json` in the state volume (`CHAT_ARCHIVER_DATA`, mounted from
`~/chat-archiver-data`) records one marker per (day, filename):

- `archived` - uploaded to the hub; skipped on reruns
- `empty` - the trigger returned no messages that day; skipped on reruns
- `noaccess` - the trigger answered HTTP 502 (chat inaccessible, e.g.
  InsufficientPrivileges); recorded without retries, logged once as
  "skipped (no access)", never counted as a failure; skipped on reruns

Failed chat-days (timeouts, 429, other 5xx, network errors) get no marker,
so the next run retries them. If the state
file is ever lost, reruns simply re-fetch and overwrite the same filenames
- no duplicates. A corrupt state file is kept aside as
`state.json.bad-<timestamp>` and the run continues with fresh state.

## Failure semantics

- HTTP 502 from get-content means the chat is inaccessible (user decision
  on issue #111): one attempt, no retry, `noaccess` state marker, log line
  "skipped (no access)", not counted as a run failure.
- Other per chat-day errors: 1 initial attempt + 3 retries with
  exponential backoff (2 s / 4 s / 8 s). `CHAT_DELAY_SECONDS` (default 0.5)
  paces calls between chat-days to avoid 429s.
- A failing chat never blocks other chats; failures are logged per
  chat-day and reported in the run summary.
- Exit codes: `0` clean (no-access skips are not failures), `1` some
  chat-days failed (journal lists them), `2` fatal (configuration,
  list-shape mismatch, unreadable state).

## Secrets

`LIST_CHATS_URL` / `GET_CHAT_URL` carry `sig=` signature credentials. They
live only in `~/.config/containers/systemd/chat-archiver.env` (mode 600),
never in the repo, docs, or logs: the script reads them from the
environment and its error rendering strips URLs by design.

## Repo files

| file | purpose |
|---|---|
| `scripts/chat-archiver/chat_archiver.py` | the job (stdlib-only Python 3) |
| `scripts/chat-archiver/test_chat_archiver.py` | stdlib unittest suite (unit + fake-endpoint e2e) |
| `scripts/chat-archiver/Containerfile` | image build (podman) |
| `scripts/chat-archiver/chat-archiver.container` | quadlet unit content |
| `scripts/chat-archiver/chat-archiver.timer` | systemd timer content |
| `scripts/chat-archiver/chat-archiver.env.example` | env template (placeholders only) |

## Network mode (verified 2026-12-09, podman 4.9.3)

Both modes reach the hub from a container on this box:

- `Network=host` + `HUB_URL=http://127.0.0.1:8080` (deployed default) -
  loopback, independent of tailscale state.
- Default slirp networking + `HUB_URL=http://100.115.215.10:8080` (tailnet
  IP) - verified reachable; use if host networking must be avoided.

The hub is deployed without `ACTIVITY_TOKEN`, so media PUTs need no
token; the script supports `HUB_TOKEN` only if that ever changes. Do not
change the hub's auth configuration for this.

## Deploy (WSL Ubuntu-24.04, rootless podman)

```sh
# 1. build the image (source dir, not the repo root)
podman build -t localhost/chat-archiver:latest \
  <repo>/scripts/chat-archiver

# 2. state dir (volume target)
mkdir -p ~/chat-archiver-data

# 3. env file with the real trigger URLs - mode 600, never committed
cp <repo>/scripts/chat-archiver/chat-archiver.env.example \
   ~/.config/containers/systemd/chat-archiver.env
#    edit: fill LIST_CHATS_URL / GET_CHAT_URL (HUB_URL default is correct
#    for Network=host); then:
chmod 600 ~/.config/containers/systemd/chat-archiver.env

# 4. install units: quadlet .container + plain .timer
#    (podman 4.9's quadlet does not copy plain unit files, so the timer
#    goes to the standard user unit path)
cp <repo>/scripts/chat-archiver/chat-archiver.container \
   ~/.config/containers/systemd/chat-archiver.container
cp <repo>/scripts/chat-archiver/chat-archiver.timer \
   ~/.config/systemd/user/chat-archiver.timer
systemctl --user daemon-reload

# 5. first run: manual trigger (this performs the full 2026-11-01 backfill;
#    thousands of paced Power Automate calls - measured ~2 s per call, so
#    budget 1-2 hours; systemd will not time it out: TimeoutStartSec=infinity)
systemctl --user start chat-archiver.service
journalctl --user -u chat-archiver.service -f

# 6. verify the archive landed
ls ~/activity-server-data/media/chats/2026/11/
#    every day x chat day shows one JSON (empty days have no file by design;
#    the state file records them)

# 7. enable the schedule
systemctl --user enable --now chat-archiver.timer
systemctl --user list-timers chat-archiver.timer
```

Notes:

- Step 5 reruns are safe at any time; the state file skips what is done.
- The env file must exist before the service starts (systemd fails the
  unit on a missing `EnvironmentFile` - intentional: running without the
  trigger URLs must be impossible).
- Upgrading the script: rebuild the image and `daemon-reload`; the image
  tag `latest` is re-read on the next service start.

## Verification commands

```sh
journalctl --user -u chat-archiver.service -n 50      # run summary lines
ls ~/activity-server-data/media/chats/                # archive tree
cat ~/chat-archiver-data/state.json                   # completion markers
systemctl --user list-timers chat-archiver.timer      # next 00:30 HKT run
```

## Release path (即發)

Deploy immediately after the PR merges: build on WSL (`podman build`,
step 1), install units + env (steps 2-4), manual trigger once (step 5),
verify the backfill (step 6), enable the timer (step 7). Each later run
tops up the previous day automatically at 00:30 Asia/Hong_Kong.
