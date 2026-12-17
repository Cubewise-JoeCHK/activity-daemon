#!/usr/bin/env bash
# Prefect host worker venv bootstrap (activity-daemon #145, prefect-phase1).
# Rebuilds ~/.local/prefect-venv at the pinned Prefect version (same as the
# server container image tag) and creates the devbox-host work pool on the
# running server. uv drives the venv because python3-venv (ensurepip) is
# not installed on the WSL host; the system python3.12 is used directly.
# Idempotent: safe to re-run (pool creation checks existence first).
set -euo pipefail

PREFECT_VERSION=3.9.8
WORK_POOL=devbox-host
VENV="$HOME/.local/prefect-venv"

if "$VENV/bin/prefect" version 2>/dev/null | grep -E "Version:[[:space:]]+$PREFECT_VERSION$" >/dev/null; then
    echo "venv already at prefect $PREFECT_VERSION"
else
    uv venv --clear --python /usr/bin/python3.12 "$VENV"
    uv pip install --python "$VENV/bin/python" "prefect==$PREFECT_VERSION"
fi

# Worker contract (issue AC amended by PM decision): the server API is
# reached on host loopback only — never through the basic-auth vhost.
export PREFECT_API_URL=http://127.0.0.1:4200/api
if "$VENV/bin/prefect" work-pool inspect "$WORK_POOL" >/dev/null 2>&1; then
    echo "work pool '$WORK_POOL' already exists"
else
    "$VENV/bin/prefect" work-pool create --type process "$WORK_POOL"
fi
