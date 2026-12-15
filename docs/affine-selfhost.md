# AFFiNE self-host runbook (workspace.joechowhk.internal)

Issue: activity-daemon#120 (milestone affine-stage-1). Deployed 2026-12-15.
Stack: AFFiNE 0.27.4 (ghcr.io/toeverything/affine) + its own pgvector pg16 +
redis 8.2, rootless podman quadlets on the devbox (WSL Ubuntu-24.04), ingress
via devbox-caddy at **http://workspace.joechowhk.internal** (plain http by
house design, tailnet/WARP-only via the dnsmasq wildcard — no per-vhost DNS).

Copies of every applied file live in `docs/affine-applied/` (env files as
`.example` — the real ones hold a generated password and are never committed).
Source of truth on the box: the paths below.

## Layout

| What | Path (on devbox WSL) |
| --- | --- |
| App config (0.27 config.json) | `/opt/affine/config/config.json` |
| Container health probe | `/opt/affine/config/healthcheck.js` |
| App env (DATABASE_URL etc., 0600) | `/opt/affine/quadlets/env/affine.env` |
| Postgres env (password, 0600) | `/opt/affine/quadlets/env/affine-postgres.env` |
| Backup script | `/opt/affine/scripts/backup.sh` |
| Quadlets | `~/.config/containers/systemd/affine{,-postgres,-redis}.container`, `affine.network` |
| Hand-written units | `~/.config/systemd/user/affine-migration.service`, `affine.target` |
| Postgres data | `/srv/affine/postgres` |
| Blob/file storage | `/srv/affine/storage` |
| DB dumps | `/srv/affine/backups` |
| Caddyfile vhost | `/opt/infrastructure/Caddyfile` (block: `http://workspace.joechowhk.internal`) |

Box rules honoured: `/opt` holds definitions, `/srv` holds data; private
`affine.network` (Internal=true) for postgres/redis — only the app joins
`devbox-shared.network`, which is what the caddy vhost resolves as `affine:3010`.
No PublishPort — the tailnet reaches AFFiNE only through caddy.

## Why the migration is not a quadlet

The official compose runs `affine_migration` (one-shot
`node ./scripts/self-host-predeploy.js`) before the app. Quadlet generates
`podman run -d` under `Type=notify` (reported started when the container
starts), so systemd could never observe migration completion; a quadlet
one-shot would therefore start `affine` too early. `affine-migration.service`
is a hand-written user unit: foreground `podman run` under `Type=oneshot`,
with `ExecStartPre` loops that wait for the podman-native healthchecks of
postgres/redis (`After=` only orders unit start, not health).
`affine.service` is `Requires=`/`After=` it — the app only starts after a
successful migration, matching compose's `service_completed_successfully`.
The predeploy is idempotent and runs on every boot.

## 0.27.x self-host gotchas honoured

- `config.json` is the configuration source (env vars no longer preferred
  since 0.27). `server.externalUrl` must exactly match the browsed URL —
  the CORS allowlist is built from it.
- `AFFINE_BACKEND_RUNTIME_CONFIG_PATH=/root/.affine/config/config.json` and
  `DEPLOYMENT_TYPE=selfhosted` in `affine.env` (the Rust runtime ignores the
  default config path; see toeverything/AFFiNE discussion #15553).
- `copilot.enabled: false` this stage.
- `AFFINE_INDEXER_ENABLED=false` per the official compose (lexical search
  would need a separate Manticore container — future stage).
- `POSTGRES_HOST_AUTH_METHOD=trust` from the official compose was
  deliberately dropped: password auth via `affine-postgres.env`, DB reachable
  only on the internal network.

## Day-2 operations

Start/stop the whole stack (target pattern, like airflow3):

```bash
systemctl --user start affine.target   # postgres → redis → migration → app
systemctl --user stop affine.target
systemctl --user status affine.service affine-migration.service
podman ps --format '{{.Names}} {{.Status}}' | grep affine
journalctl --user -u affine.service -f
journalctl --user -u affine-migration.service   # migration log
```

Restart the ingress (vhost changes) — WARNING, tunnel coupling: the
devbox-exception cloudflared tunnel shares caddy's network namespace
(`--network=container:devbox-caddy`), so a plain
`systemctl --user restart devbox-caddy` wedges podman ("has dependent
containers … must be removed before it") and takes the whole ingress down
(seen live 2026-12-15). Also note `podman rm` refuses a RUNNING container —
stop the systemd service first so its ExecStop removes the container. The
tested safe sequence:

```bash
systemctl --user stop devbox-cloudflared
systemctl --user stop devbox-caddy       # ExecStop removes the container
podman rm -f devbox-caddy 2>/dev/null || true   # only if a leftover remains
# edit /opt/infrastructure/Caddyfile here
systemctl --user reset-failed devbox-caddy devbox-cloudflared
systemctl --user start devbox-caddy
systemctl --user start devbox-cloudflared
```

Also: bring the affine stack up BEFORE adding the vhost block. (The two
ingress outages hit on 2026-12-15 were both podman dependency wedges, not
caddy config errors — but a vhost whose upstream doesn't exist yet is a
502-waiting-to-happen, and there is no reason to sequence it that way.)

## Backup (AC: scheduled pg_dump)

Daily 04:00 host cron (staggered after the 03:00 TM1 backup, before the
04:30 r2-backup timer):

```
0 4 * * * XDG_RUNTIME_DIR=/run/user/1000 /opt/affine/scripts/backup.sh >> /srv/affine/backups/cron.log 2>&1
```

`backup.sh` dumps via `podman exec affine-postgres pg_dump -U affine -d
affine | gzip` into `/srv/affine/backups/affine-db-<ts>.sql.gz`, keeps the
newest 14, logs to `/srv/affine/backups/backup.log`. Blobs/files are plain
files under `/srv/affine/storage` (not in the dump). Restore: stop the
stack, empty `/srv/affine/postgres`, start postgres alone, then
`podman exec -i affine-postgres psql -U affine -d affine < dump.sql`.
Offsite (restic/R2) coverage is NOT wired for AFFiNE this stage — same
posture as the TM1 pg backups; a future issue can add `/srv/affine` to
r2-backup.

## Upgrade (release path)

1. Check the latest stable tag (0.27.5 was still beta at deploy time):
   `gh api repos/toeverything/AFFiNE/releases --jq '[.[].tag_name][0:10]'`
2. Repin the image in BOTH `affine.container` and
   `affine-migration.service` (they must match — the predeploy migrates for
   the exact server version).
3. Apply the two edited files + `systemctl --user daemon-reload`.
4. `systemctl --user restart affine.target`, watch `journalctl --user -u
   affine-migration.service`, then verify login + a doc intact.

## Verification record (2026-12-15, live)

- Three containers healthy: `affine` / `affine-postgres` / `affine-redis` all
  `Up (healthy)` (podman-native healthchecks green).
- Migration ran on first boot and again on each restart/reboot
  (`affine-migration.service` Finished, status 0; idempotent predeploy).
- HTTP: `curl -sI http://workspace.joechowhk.internal` → 302 →
  `/admin/setup` (fresh-instance first-run state) from WSL AND from the
  Windows host (`curl.exe -L` follows to 200). `X-Request-Id:
  selfhosted:...` confirms `DEPLOYMENT_TYPE=selfhosted` took effect.
- Reboot survival: full `wsl --shutdown`, power-on equivalent — affine.target
  (enabled), app/postgres/redis, devbox-caddy and devbox-cloudflared all
  auto-started; vhost answering again; healthcheck passed.
- Persistence: canary row (postgres table) and canary file
  (`/srv/affine/storage/issue120-canary.txt`) both survived a full
  `systemctl --user restart affine.target`; canaries removed afterwards so
  the owner gets a clean instance.
- Backup: `/opt/affine/scripts/backup.sh` manual run →
  `affine-db-20261215-123605.sql.gz` (33 KB, valid dump, 92 CREATE TABLE
  statements) + `backup.log`; cron line installed (daily 04:00).
- Memory footprint (`podman stats --no-stream`, warm, idle):
  affine 159.7 MB, affine-postgres 21.6 MB, affine-redis 5.4 MB
  (~187 MB total).
- Owner first-run (deliberately NOT done by the agent — first registered
  user becomes admin): browse http://workspace.joechowhk.internal and
  complete the admin setup.
