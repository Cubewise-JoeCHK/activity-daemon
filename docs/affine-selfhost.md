# AFFiNE self-host runbook (workspace.joechowhk.internal)

> **RETIRED 2026-12-16 (activity-daemon#133)** — the stack is decommissioned.
> This runbook stays as the retirement + revival record; everything below is
> historical unless a section says otherwise.
>
> **Why:** owner decision 2026-12-16, recorded on #127 (verbatim:
> 「就直接不要AFFiNE吧... 我需要的是wiki」). The knowledge surface is now the
> OpenKnowledge wiki (ok.joechowhk.internal, #129); AFFiNE (#120/#125) was
> retired, not deleted — retirement is reversible by design.
>
> **What was done (2026-12-16, live box):**
>
> - Final verified pg_dump: `/srv/affine/backups/affine-db-20261216-210106.sql.gz`
>   (94 KB; restore-tested into a scratch DB with `ON_ERROR_STOP=1`,
>   91/91 public tables matching the live DB).
> - Stack stopped and off at boot: `systemctl --user disable affine.target`
>   AND the quadlet-generated units masked (`affine.service`,
>   `affine-postgres.service`, `affine-redis.service`,
>   `affine-network.service`). Masking is required, not optional: quadlet's
>   generator re-links those units into `default.target` on EVERY
>   daemon-reload, so a plain disable does not survive a reboot (verified
>   live — disable, then daemon-reload, then the units were back as
>   `generated`/wanted). Masked units cannot be started, so the containers
>   stay down across WSL reboots while the quadlet files remain on disk.
>   Note: stopping via the target alone did not propagate to the members
>   (masked members) — stop the three units explicitly.
> - Ingress: the `http://workspace.joechowhk.internal` vhost block removed
>   from `/opt/infrastructure/Caddyfile`; caddy reloaded with the
>   cloudflared-coupled sequence below. Post-check: ok. and hub. 200,
>   workspace unusable — the http leg gets the box-wide generic
>   unmatched-host 308→https (identical for ANY unknown *.internal name,
>   same posture as the retired tm1-*/cw. vhosts) and the https leg
>   dead-ends at TLS (no cert for the host). No AFFiNE upstream exists.
> - The daily 04:00 pg_dump cron line (and its comment) removed from the
>   user crontab; no dumps are scheduled any more.
>
> **What remains on disk (untouched):** `/srv/affine/{postgres,storage,
> backups}` (incl. the final verified dump above — no prune can remove it
> now that the cron is gone), `/opt/affine/{config,quadlets,scripts}`,
> quadlet files `~/.config/containers/systemd/affine*`, hand-written units
> `~/.config/systemd/user/affine{,-migration}.*`, and the pre-retirement
> Caddyfile/crontab copies in `~/assets/affine-retire/`.
>
> **How to revive:**
>
> 1. `systemctl --user unmask affine.service affine-postgres.service
>    affine-redis.service affine-network.service`
> 2. `systemctl --user daemon-reload`
> 3. `systemctl --user start affine.target` (postgres → redis → migration
>    → app; watch `journalctl --user -u affine-migration.service`)
> 4. Re-add the vhost from `docs/affine-applied/caddyfile-block.conf` into
>    `/opt/infrastructure/Caddyfile` using the cloudflared-coupled sequence
>    below — bring the stack up BEFORE the vhost.
> 5. Re-add the 04:00 cron line (Backup section below) if scheduled dumps
>    are wanted again; run `/opt/affine/scripts/backup.sh` once and
>    check `/srv/affine/backups/backup.log`.
> 6. Verify: three containers healthy, vhost answers 302 → login, and
>    ok./hub. vhosts unaffected.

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
- `copilot.enabled` flipped to true in issue #125 — see the AI (copilot BYOK)
  section below.
- `AFFINE_INDEXER_ENABLED=false` per the official compose (lexical search
  would need a separate Manticore container — future stage).
- `POSTGRES_HOST_AUTH_METHOD=trust` from the official compose was
  deliberately dropped: password auth via `affine-postgres.env`, DB reachable
  only on the internal network.

## AI (copilot BYOK) — issue #125, applied 2026-12-16 — **RETIRED with AFFiNE (#133)**

> Everything in this section is AFFiNE-specific (copilot config, BYOK
> profiles, the UI steps) and is retired with the stack; kept as the
> historical record and for revival. The Lemonade-host subsection below is
> the exception — see its own banner.

Copilot BYOK (workspace admins bring their own AI endpoint) runs editing AI
actions (改寫、續寫、摘要、chat) against the local Lemonade Server instead of
cloud keys. Lemonade is OpenAI-compatible and lives on the Windows host, so
from WSL it is only reachable via the WSL NAT gateway IP:
`http://172.25.160.1:11434/v1`, model id `Qwen4-35B-A3B-GGUF`.

Config fields (verified against the v0.27.4 `config.schema.json` release
asset — field names match it exactly):

```json
"copilot": {
  "enabled": true,
  "byok": {
    "enabled": true,
    "allowCustomEndpoint": true,
    "allowPrivateEndpoint": true
  }
}
```

`allowPrivateEndpoint` is what permits BYOK endpoint probes to private
network targets (172.16.0.0/12) — without it the UI probe of the Lemonade
endpoint is refused. `server.externalUrl` is untouched (CORS allowlist is
built from it).

Two config layers exist; keep them consistent:

1. The file `/opt/affine/config/config.json` (mounted at
   `/root/.affine/config`) — read at startup, nested-object form as above.
2. DB overrides in the `app_configs` table — written by the CLI
   `import-config`, which the running server applies over the file.

`import-config` quirk (verified live): the import file must use the DOTTED
descriptor keys — a nested `"byok": {...}` object fails validation with
`Unknown config [byok]` and writes nothing (validation runs before save).

```bash
cat > /opt/affine/config/byok-import.json <<'EOF'
{
  "copilot": {
    "enabled": true,
    "byok.enabled": true,
    "byok.allowCustomEndpoint": true,
    "byok.allowPrivateEndpoint": true
  }
}
EOF
podman exec -e SERVER_FLAVOR=script affine node ./dist/main.js \
  import-config /root/.affine/config/byok-import.json
rm /opt/affine/config/byok-import.json
# then verify the rows landed:
podman exec affine-postgres psql -U affine -d affine \
  -c "SELECT id, value FROM app_configs WHERE id LIKE 'copilot%';"
```

The plain `node ./dist/main.js` form is the image's own `cli` script
(`package.json`: `cross-env SERVER_FLAVOR=script node ./dist/main.js`);
`import-config [path]` is a listed subcommand of `--help`. Older
`node --import ./scripts/register.js` incantations do not apply to 0.27.4.

Restart after a config change is the plain stack restart (no vhost change,
so the caddy/cloudflared dance does NOT apply):

```bash
systemctl --user restart affine.target
```

Post-restart verification (all green 2026-12-16): three containers healthy;
`curl -s http://workspace.joechowhk.internal/graphql -H 'content-type:
application/json' -d '{"query":"{ serverConfig { features } }"}'` lists
`Copilot` in features (the CopilotFeatureService flips that feature from
`copilot.enabled` at config.init); Lemonade still fetchable from inside the
container.

Owner UI steps (final acceptance check): sign in → workspace Settings →
Integrations → AI BYOK → add a provider of type **OpenAI** → endpoint
`http://172.25.160.1:11434/v1` → model id `Qwen4-35B-A3B-GGUF` → API key:
any non-blank placeholder (Lemonade does not validate keys — but see the
regression section below: blank/whitespace keys 500) → save, then run one
AI edit action in the editor. Capability choice matters: Connect runs a
probe and blocks until every declared check verifies — against this
Lemonade build `chat` and `tool_calling` (Actions) verify, `structured`
fails with `invalid_response`, so leave "Structured output" OFF for this
model (vision/transcript declare no probe checks and are harmless).

Caveats:

- **Dynamic IP** — `172.25.160.1` is the WSL NAT gateway address of the
  Windows host; it can change after host network changes or reboots.
  Re-find it with `ip route show default` in WSL (gateway column) and
  update the endpoint in AI BYOK settings to match.
- **Usage cap** — community notes for older AFFiNE versions mention an
  unlimited-copilot flag; 0.27.4 has no such config flag (the schema's
  `flags` module only carries `allowGuestDemoWorkspace`) and selfhosted has
  no payment module — no cap applies. BYOK usage is recorded as
  quota-exempt (`countQuotaExemptByokUsage` in the server dist).
- **Known limitation, out of scope** — workspace indexing / semantic search
  stays Gemini-bound; BYOK here covers the editing AI actions only.

### Lemonade host fact: `reasoning_effort` template mismatch (fixed 2026-12-16) — **STILL LIVE**

> This one is a Lemonade-host (Windows) fact, NOT an AFFiNE fact: the
> chat-template patch and the operational notes below serve every
> OpenAI-compatible consumer of the box (the activity pipeline, the wiki
> pipeline's chat work) — they stay live after the AFFiNE retirement
> (#133). AFFiNE just happened to be the consumer that exposed the bug.

AFFiNE chat with "Extended thinking" ON sends `reasoning_effort: "medium"`
(hardcoded `effort:"medium"` in the 0.27.4 dist when the turn enables
reasoning; no config knob exists for the value). The Qwen4-35B GGUF chat
template accepts only `xhigh / high / low / off` (its own jinja check), so
llama-server 400s: `reasoning_effort "medium" is not supported by the chat
template, supported levels: low, high, xhigh` — AFFiNE shows the turn as
failed. The activity pipeline is unaffected (it never sends
reasoning_effort).

Fix applied on the Lemonade host (Windows): patched chat template file
`C:\ai-models\lemonade-templates\Qwen4-35B-A3B-chat-template.jinja` — the
GGUF's embedded template extracted from `tokenizer.chat_template` metadata
plus two lines: `medium` added to the accepted-levels tuple and a remap
`{%- if reasoning_effort == 'medium' -%}{%- set reasoning_effort = 'high'
-%}{%- endif -%}` right after the validation block (medium ≡ high; the
template only branches on `off`). Wired via Lemonade config
`llamacpp.vulkan_args` (this box runs the vulkan backend): applied with
`POST /internal/set` (`{"llamacpp":{"vulkan_args":"--flash-attn on
--chat-template-file C:/ai-models/lemonade-templates/
Qwen4-35B-A3B-chat-template.jinja"}}`), then `POST /v1/unload` + one warm
request to reload — the ~1-2 min reload drops every consumer of the model
during the window. Verified: medium/high/xhigh/plain all 200 afterwards.

Operational notes:

- Lemonade's launcher IGNORES the generic `llamacpp.args` config key for
  this build — only the backend-specific key (`vulkan_args` here) reaches
  the llama-server command line (verified via `Get-CimInstance
  Win32_Process`). Configure flags through the backend-specific key.
- The config edit persists in Lemonade's config.json via `/internal/set`
  (no lemond restart needed) but llama-server bakes args at model LOAD — a
  config change requires unload + reload to take effect.
- Template maintenance: if the GGUF is re-downloaded/updated, re-export
  `tokenizer.chat_template` from the new file and re-apply the two-line
  patch. Rollback: remove `--chat-template-file …` from `llamacpp.
  vulkan_args` and reload — the model's embedded template takes over again.
- Without this patch the owner-side workaround is toggling "Extended
  thinking" OFF in the AFFiNE chat panel (per-user client state; the
  request then carries no reasoning_effort at all).

### Regression 2026-12-16: "Connection failed" / `credential is required` — **RETIRED with AFFiNE (#133)**

Owner hit `Connection failed` on BOTH "Test connection" and "Connect";
server logs: repeated GraphQL `internal_server_error: Error: credential is
required`. Root cause (verified by live repro on the running stack):

- The 0.27.4 runtime throws a bare 500 — not a 400 — when the API key
  arriving in the GraphQL input is blank. An **empty or whitespace-only**
  key (`""`, `"   "`) in `probeWorkspaceByokDraft` /
  `createWorkspaceByokProfile` reproduces `Error: credential is required`
  exactly; a `null` key on a fresh draft gives the sibling 500
  `draft probe requires either credential or stored profile revision`; an
  **unreadable stored credential** gives `credential_unavailable`. Any
  non-empty string works (probe `verified`, create persists, stored probe
  decrypts) — Lemonade ignores the key value.
- UI wiring (from the frontend bundle): the Connect button runs the draft
  probe FIRST and only saves if it passes, so one failing probe fails both
  buttons identically. The dialog's enable-flag tests the key field
  UNTRIMMED (`!!$`), so a whitespace key passes the UI and dies server-side;
  the API-key state is also reset to empty on dialog open. Net: make sure
  the API key field really contains a non-blank placeholder before clicking.
- Upstream gap (0.27.4, not fixable server-side here): blank keys should be
  a 400 user-input error; instead they surface as 500 + generic UI failure.

Server config: `crypto.privateKey` is REQUIRED for persistent BYOK (the
runtime encrypts workspace API keys into `ai_workspace_byok_configs.
encrypted_api_key`, envelope `byok:v1:…`; its own error strings say
"stable crypto.privateKey is required for/when persistent BYOK"). Applied
2026-12-16: stable EC P-256 PKCS#8 PEM generated with AFFiNE's own fallback
generator (`generateKeyPairSync("ec",{namedCurve:"prime256v1"})`), written
into `/opt/affine/config/config.json` under `"crypto"`; stack restarted;
stored-profile probe re-verified green afterwards. It lives in the config
file (NOT `AFFINE_PRIVATE_KEY` env) because the node CryptoHelper parses the
value as PEM — a systemd EnvironmentFile cannot carry the newlines. Anything
encrypted under the previous empty-config derivation breaks on the switch
(verified: old row turned `credential_unavailable`) — delete and re-add
profiles after changing the key. The repo mirror
`docs/affine-applied/config.json` carries a PLACEHOLDER PEM; the real key
exists only on the box (never commit it). Worktree test flow for repro:
mint a short-lived admin session row (user_sessions needs a UUID
`session_id` — the cookie parser validates it as a UUID), call the
`probeWorkspaceByokDraft` GraphQL mutation, then remove the debug rows.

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

## Backup (AC: scheduled pg_dump) — **cron RETIRED (#133)**; script and line kept for revival

The scheduled dump is retired with the stack: the cron line (and its
comment) was removed from the user crontab on 2026-12-16 — nothing dumps
on a schedule any more, and the final pre-retirement dump
`affine-db-20261216-210106.sql.gz` sits in `/srv/affine/backups/`
(restore-verified, 91/91 tables). With the cron gone, no prune can ever
remove it. Manual `/opt/affine/scripts/backup.sh` still works when the
stack is running. The 04:00 line below is the revival reference:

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

## Upgrade (release path) — **RETIRED with AFFiNE (#133)**; kept for revival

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
