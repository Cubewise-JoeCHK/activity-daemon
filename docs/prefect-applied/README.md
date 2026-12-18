# Prefect orchestration layer — applied configs (prefect-phase1, #145)

Deployed 2026-12-17 on the devbox (WSL Ubuntu-24.04). Stack: Prefect
**3.9.8** (pinned everywhere), server as a rootless podman quadlet (SQLite
on `/srv/prefect`), worker as a systemd **user** service from a host venv,
ingress via devbox-caddy at **http://prefect.joechowhk.internal** — no
auth, by owner decision 2026-12-18 (single-owner tailnet; the flow steps
execute host commands, so exposure stays tailnet-only regardless). Repo is
canonical (same convention as `docs/ks-applied/`, `docs/ok-applied/`):
every applied file lives here; the diff/verify commands below are the
drift check.

AC amendments (PM decisions, recorded on the issue):
- The worker does NOT connect over the vhost — the server's API port is
  published on host loopback only (`127.0.0.1:4200`) and the worker's
  `PREFECT_API_URL` points there; the caddy vhost serves browser/UI
  access only.
- `PREFECT_UI_API_URL=http://prefect.joechowhk.internal/api` is set on the
  server: without it the UI calls `http://0.0.0.0:4200` (built from the
  bind host) and the dashboard shows "Unable to connect to Prefect
  server" even though the API is reachable. Found live 2026-12-18.
- Direct deep links (e.g. pasting `/v2/dashboard`) 404 on this build —
  the SPA routes work when you enter at `/` and navigate inside the UI
  (the app itself redirects to its `/v2/...` client routes).

Auth history: deployed 2026-12-17 with caddy basic auth; the owner chose
to remove it 2026-12-18. Re-enable (files kept on the box): re-add
`import /data/static/prefect-basic-auth.conf` as the first line of the
block in `/opt/infrastructure/Caddyfile`, then
`podman exec devbox-caddy caddy reload --config /etc/caddy/Caddyfile`.
The hash snippet (`devbox-caddy-data:/data/static/`) and the plaintext
recovery copy (`/opt/infrastructure/prefect-auth.env`, 600) remain only
for that revert.

## Layout (what is deployed where)

| What | Repo copy (canonical) | Deployed path (devbox WSL) |
| --- | --- | --- |
| Server quadlet | `prefect-server.container` | `~/.config/containers/systemd/prefect-server.container` (+ mirror in `/opt/prefect/`) |
| Worker unit | `prefect-worker.service` | `~/.config/systemd/user/prefect-worker.service` (+ mirror in `/opt/prefect/`) |
| Worker venv bootstrap | `prefect-worker-bootstrap.sh` | `/opt/prefect/prefect-worker-bootstrap.sh` (executable) |
| caddy vhost block | `caddyfile-block.conf` | appended to `/opt/infrastructure/Caddyfile` |
| basic-auth snippet (hash only, unused — revert only) | — (secret; NOT in repo) | `devbox-caddy-data:/data/static/prefect-basic-auth.conf` |
| Plaintext recovery copy (unused — revert only) | — (secret; NOT in repo) | `/opt/infrastructure/prefect-auth.env` (chmod 600, owner joechk) |
| Server SQLite state | — | `/srv/prefect` (bind-mounted to `PREFECT_HOME=/var/lib/prefect` in the container) |

Conventions honoured: `/opt` = definitions, `/srv` = data; the container
joins `devbox-shared.network` (caddy resolves `prefect-server:4200`); the
only port publish is `127.0.0.1:4200:4200` (host loopback, never routable —
the tailnet reaches the server through caddy only); analytics off
(`PREFECT_SERVER_ANALYTICS_ENABLED=false` in both quadlet and worker unit —
the only phone-home setting with a default endpoint; verified against the
pinned image via `prefect config view --show-defaults`). Boot persistence:
wants-symlinks in `~/.config/systemd/user/default.target.wants/` (the
quadlet one points at the generator path, the box pattern; the worker unit
is `systemctl --user enable`d).

## Deploy (fresh box or full redeploy)

```bash
# server data dir (root-owned /srv — one-time)
wsl -d Ubuntu-24.04 -u root -- bash -lc 'mkdir -p /srv/prefect && chown joechk:joechk /srv/prefect'

# server quadlet (podman-4.9 rules: verify with a manual generator run
# BEFORE daemon-reload — docs/openknowledge-selfhost.md gotcha)
cp docs/prefect-applied/prefect-server.container ~/.config/containers/systemd/
/usr/lib/systemd/user-generators/podman-user-generator /tmp/qgen /tmp/qgen /etc && ls /tmp/qgen | grep prefect
systemctl --user daemon-reload
systemctl --user start prefect-server.service

# worker (venv + work pool, then unit)
cp docs/prefect-applied/prefect-worker.service ~/.config/systemd/user/
/opt/prefect/prefect-worker-bootstrap.sh   # or run the repo copy
systemctl --user daemon-reload
systemctl --user enable --now prefect-worker.service
ln -sfn /run/user/1000/systemd/generator/prefect-server.service ~/.config/systemd/user/default.target.wants/prefect-server.service

# caddy (only AFTER the server is up)
# 1. append docs/prefect-applied/caddyfile-block.conf to /opt/infrastructure/Caddyfile
#    (auth-free by owner decision 2026-12-18; revert notes at the top of this README)
# 2. podman exec devbox-caddy caddy validate --config /etc/caddy/Caddyfile
# 3. podman exec devbox-caddy caddy reload --config /etc/caddy/Caddyfile
```

## Verify (live)

```bash
podman ps --format '{{.Names}} {{.Status}}' | grep prefect        # Up (healthy)
curl -s http://127.0.0.1:4200/api/health                           # true
ls /srv/prefect/prefect.db                                         # SQLite on the volume
curl -s -o /dev/null -w '%{http_code}\n' http://prefect.joechowhk.internal/                          # 200 (no auth)
PREFECT_API_URL=http://127.0.0.1:4200/api ~/.local/prefect-venv/bin/prefect work-pool inspect devbox-host | grep status   # READY
systemctl --user restart prefect-server.service   # container healthy again, pool survives
systemctl --user restart prefect-worker.service   # worker reconnects, pool READY again
```

Drift check (repo vs deployed):

```bash
diff docs/prefect-applied/prefect-server.container ~/.config/containers/systemd/prefect-server.container
diff docs/prefect-applied/prefect-worker.service   ~/.config/systemd/user/prefect-worker.service
diff docs/prefect-applied/prefect-worker-bootstrap.sh /opt/prefect/prefect-worker-bootstrap.sh
# Caddyfile: the deployed file is the aggregate (all vhosts); the repo copy
# holds only this stack's block — check the block text matches the tail.
```

## Reboot check (owner, after next WSL/Windows restart)

A real host reboot cannot be run from an agent session; expected: linger +
wants-symlinks bring everything back. One command per line, in order:

```bash
systemctl --user is-active prefect-server.service prefect-worker.service devbox-caddy devbox-cloudflared
podman ps --format '{{.Names}} {{.Status}}' | grep -E 'prefect|caddy'          # prefect-server Up (healthy)
curl -s http://127.0.0.1:4200/api/health                                        # true
curl -s -o /dev/null -w '%{http_code}\n' http://prefect.joechowhk.internal/    # 200 (no auth)
PREFECT_API_URL=http://127.0.0.1:4200/api ~/.local/prefect-venv/bin/prefect work-pool inspect devbox-host | grep status  # READY
```

If `prefect-server` shows `Up … (health: starting)` for minutes and
`journalctl --user -u prefect-server.service` shows `unable to get systemd
connection to … healthchecks … /run/user/1000/systemd/private: connect:
connection refused`: the user manager's private socket lost its path
binding (podman 4.9 registers healthchecks as systemd user transient
timer+service; hit live 2026-12-17). Fix without stopping anything:
`systemctl --user daemon-reexec`, then
`systemctl --user restart prefect-server.service` — registration succeeds
and probes run every 30s. A fresh boot is immune (the manager re-creates
the socket at startup); the daemon-reexec recipe is the same-day repair.

## Credential management

Removed 2026-12-18 by owner decision — the vhost is auth-free
(tailnet-only). The former basic-auth material is kept solely for the
one-line revert described at the top of this README; rotate it if you
ever re-enable (new password → `caddy hash-password` → `podman cp` the
snippet → reload caddy → refresh the recovery copy).

## Known limits / day-2 notes

- Single-node SQLite is the locked phase-1 posture; blocks #146/#147 build
  flows on this server.
- The worker runs `prefect worker start --pool devbox-host` (process pool)
  — flow runs execute as joechk on the host, which is the point (podman
  exec / systemd reach for the nightly chain).
- UI: plain http (same posture as every .internal vhost except ok/git);
  no auth by owner decision 2026-12-18 — tailnet-only is the access
  control. Enter at `/` and navigate inside the app (direct deep links
  404 on this build).

## Nightly chain flow (#146)

Deployed 2026-12-18 on top of the layer above: flow `nightly-chain`,
scheduled **00:30 Asia/Hong_Kong daily**, five legs in order
(compile check -> chat archive -> knowledge secretary -> summaries ->
project-assistant). Per-leg trigger/completion wiring, the summaries
producer (wired by #150, leg still off), and the shadow-mode
rationale live in **`wiring.md`** — read it before touching modes.

| What | Repo copy (canonical) | Deployed path (devbox WSL) |
| --- | --- | --- |
| Flow code | `flows/nightly_chain.py` | `/opt/prefect/flows/nightly_chain.py` |
| Deploy config | `flows/prefect.yaml` | `/opt/prefect/flows/prefect.yaml` |
| Unit tests | `flows/test_nightly_chain.py` | (run from the repo copy) |
| Summaries producer (#150) | `../../scripts/summaries_daily.py` | `~/.local/bin/summaries_daily.py` |

Deployed shadow defaults (cutover is #147, nothing legacy is disabled):
compile check **verify** (the hub keeps its 00:15 compile), chat archive
**verify** (waits for the 00:30 timer run), knowledge secretary **verify**
(watches the 00:45 gateway automation), summaries **skip** (producer
wired by #150; trigger mode runs it; the leg flips only after a manual
backfill succeeds), project-assistant **trigger** (its timer is already
disabled — the flow is the only trigger).

### Deploy / update

```bash
# canonical copy out to the worker's code dir, then deploy
cp docs/prefect-applied/flows/nightly_chain.py docs/prefect-applied/flows/prefect.yaml /opt/prefect/flows/
cd /opt/prefect/flows
PREFECT_API_URL=http://127.0.0.1:4200/api ~/.local/prefect-venv/bin/prefect --no-prompt deploy --all

# summaries producer (host script; copy + executable bit only, no service)
cp scripts/summaries_daily.py ~/.local/bin/summaries_daily.py && chmod +x ~/.local/bin/summaries_daily.py
```

### Run / dry-run / inspect

```bash
# dry run (wiring checks only, no waits, no triggers) - same as pressing
# "Run" with dry=true in the UI (prefect.joechowhk.internal -> nightly-chain)
PREFECT_API_URL=http://127.0.0.1:4200/api ~/.local/prefect-venv/bin/prefect \
  deployment run nightly-chain/nightly-chain --param '{"dry": true}'

# watch the run (states + logs are in the UI)
PREFECT_API_URL=http://127.0.0.1:4200/api ~/.local/prefect-venv/bin/prefect deployment inspect nightly-chain/nightly-chain
PREFECT_API_URL=http://127.0.0.1:4200/api ~/.local/prefect-venv/bin/prefect flow-run logs <run-id>

# unit tests (pure decision logic; the worker venv has prefect)
cd docs/prefect-applied/flows && ~/.local/prefect-venv/bin/python -m unittest test_nightly_chain -v

# summaries producer tests + read-only work plan (stdlib, host python3)
cd scripts && python3 -m unittest test_summaries_daily -v
python3 ~/.local/bin/summaries_daily.py --plan

# drift check
diff docs/prefect-applied/flows/nightly_chain.py /opt/prefect/flows/nightly_chain.py
diff docs/prefect-applied/flows/prefect.yaml    /opt/prefect/flows/prefect.yaml
diff scripts/summaries_daily.py                 ~/.local/bin/summaries_daily.py
```

Per-step retries are 2x at 5-min intervals; a final failure aborts the
chain (no skip-past). The scheduled run's states and logs are the
watched-live-night surface in the UI. What #147 must flip is listed in
`wiring.md` (mode table): disable `chat-archiver.timer` before flipping
chat archive to trigger; run one manual summaries backfill (e.g.
`~/.local/bin/summaries_daily.py 2026-12-16`) before flipping that leg's
default to trigger.
