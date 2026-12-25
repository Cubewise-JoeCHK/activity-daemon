#!/usr/bin/env bash
# windows-build-hop.sh — build the activity-daemon Windows client exe on the
# Windows build box (cibuild) over SSH and pull it into <dist_dir> as
# activity-daemon-windows-x86_64.exe (+ .sha256 beside it), where the release
# workflow uploads it to the GitHub Release (issue #155). Adapted from the
# proven allo pattern (/proj/allo/main/scripts/release/windows_build.sh +
# windows-build.ps1, allo #283) via the tm1craft refinement (#1554).
#
# Usage: windows-build-hop.sh <TAG> <dist_dir>
#   e.g. windows-build-hop.sh v0.3.5 ./dist
#
# Fail-closed (allo #283's lesson): an unreachable build host FAILS loudly —
# the release is never silently shipped without the exe. Every step after
# the probe dies the same way.
#
# Delivery (#283): the cibuild account has no GitHub credential, so the
# tagged commit travels as a git bundle — created from this checkout's state
# and scp'd to the box, where windows-build.ps1 clones/fetches from the
# local bundle file. No git network, no credentials on the box (the rustup
# toolchain download stays, same as allo's uv bootstrap).
#
# Target (env-overridable):
#   ACTIVITY_DAEMON_WIN_HOST          default 172.25.160.1  (the WSL NAT
#                                     gateway = the Windows host itself from
#                                     the devbox. NEVER 127.0.0.1 — the devbox
#                                     IS WSL2, so 127.0.0.1:22 is the WSL sshd)
#   ACTIVITY_DAEMON_WIN_PORT          default 22
#   ACTIVITY_DAEMON_WIN_USER          default cibuild
#   ACTIVITY_DAEMON_WIN_KEY           default ~/.ssh/activity_daemon_windows_build_ed25519
#   ACTIVITY_DAEMON_WIN_KNOWN_HOSTS   default ~/.ssh/activity_daemon_windows_known_hosts
#                                     (pre-pinned; any host-key change fails hard)
#   ACTIVITY_DAEMON_WIN_BUILD_DIR     default C:/cibuild/activity-daemon-build
#                                     (bundle, windows-build.ps1 and repo/ live inside;
#                                     siblings allo-build/tm1craft-build show the layout)
#
# The remote commands are PowerShell syntax: the box's OpenSSH DefaultShell
# is Windows PowerShell 5.1 (verified 2026-12-26), so cmd-style quoting
# (`\"`, `%VAR%`, `&`) does not survive the hop — single-quote remote paths.
set -euo pipefail

log() { echo "[win-hop] $*"; }
die() { echo "[win-hop] FAILED: $*" >&2; exit 1; }

TAG="${1:-}"
DIST_DIR="${2:-}"
[ -n "$TAG" ] || die "usage: windows-build-hop.sh <TAG> <dist_dir>"
[ -n "$DIST_DIR" ] || die "usage: windows-build-hop.sh <TAG> <dist_dir>"

# Strict tag gate: only vX.Y.Z travels into the single-quoted remote command
# line — anything else must die here, never on the box.
if ! [[ "$TAG" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  die "TAG '$TAG' is not vX.Y.Z — refusing to build"
fi

RELEASE_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$RELEASE_DIR/../.." && pwd)"
PS1_SCRIPT="$RELEASE_DIR/windows-build.ps1"

ACTIVITY_DAEMON_WIN_HOST="${ACTIVITY_DAEMON_WIN_HOST:-172.25.160.1}"
ACTIVITY_DAEMON_WIN_PORT="${ACTIVITY_DAEMON_WIN_PORT:-22}"
ACTIVITY_DAEMON_WIN_USER="${ACTIVITY_DAEMON_WIN_USER:-cibuild}"
ACTIVITY_DAEMON_WIN_KEY="${ACTIVITY_DAEMON_WIN_KEY:-$HOME/.ssh/activity_daemon_windows_build_ed25519}"
ACTIVITY_DAEMON_WIN_KNOWN_HOSTS="${ACTIVITY_DAEMON_WIN_KNOWN_HOSTS:-$HOME/.ssh/activity_daemon_windows_known_hosts}"
ACTIVITY_DAEMON_WIN_BUILD_DIR="${ACTIVITY_DAEMON_WIN_BUILD_DIR:-C:/cibuild/activity-daemon-build}"

# win_conn_opts — ssh/scp option sets for the Windows hop. BatchMode fails
# instead of prompting; the dedicated known_hosts file pins the host key and
# any host-key change fails hard (accept-new only ever fires on first contact
# with a NEW host entry).
win_conn_opts() {
  WIN_SSH_OPTS=(-i "$ACTIVITY_DAEMON_WIN_KEY" -p "$ACTIVITY_DAEMON_WIN_PORT" -o BatchMode=yes -o ConnectTimeout=10 \
    -o StrictHostKeyChecking=accept-new -o UserKnownHostsFile="$ACTIVITY_DAEMON_WIN_KNOWN_HOSTS")
  # scp spells the port option -P
  WIN_SCP_OPTS=(-i "$ACTIVITY_DAEMON_WIN_KEY" -P "$ACTIVITY_DAEMON_WIN_PORT" -o BatchMode=yes -o ConnectTimeout=10 \
    -o StrictHostKeyChecking=accept-new -o UserKnownHostsFile="$ACTIVITY_DAEMON_WIN_KNOWN_HOSTS")
}
# SC2029 is the point here: the remote command is assembled and expanded
# client-side on purpose ($TAG/$build_dir are devbox values).
# shellcheck disable=SC2029
win_ssh()      { win_conn_opts; ssh "${WIN_SSH_OPTS[@]}" "$ACTIVITY_DAEMON_WIN_USER@$ACTIVITY_DAEMON_WIN_HOST" "$@"; }
win_scp_to()   { win_conn_opts; scp "${WIN_SCP_OPTS[@]}" "$1" "$ACTIVITY_DAEMON_WIN_USER@$ACTIVITY_DAEMON_WIN_HOST:$2"; }
win_scp_from() { win_conn_opts; scp "${WIN_SCP_OPTS[@]}" "$ACTIVITY_DAEMON_WIN_USER@$ACTIVITY_DAEMON_WIN_HOST:$1" "$2"; }

[ -f "$PS1_SCRIPT" ] || die "windows-build.ps1 not found next to this script: $PS1_SCRIPT"
[ -f "$ACTIVITY_DAEMON_WIN_KEY" ] || die "ssh key not found: $ACTIVITY_DAEMON_WIN_KEY (generate the dedicated activity-daemon build key)"

# The tag must exist in THIS checkout so the bundle can carry it. A fresh
# checkout may be missing it — fetch that one tag from origin, then fail
# closed if it is still not there.
if ! git -C "$REPO_ROOT" rev-parse -q --verify "refs/tags/$TAG^{commit}" >/dev/null; then
  log "tag $TAG not in this checkout — fetching it from origin"
  git -C "$REPO_ROOT" fetch --force origin "refs/tags/$TAG:refs/tags/$TAG" \
    || die "could not fetch tag $TAG from origin — fetch it manually and retry"
fi
git -C "$REPO_ROOT" rev-parse -q --verify "refs/tags/$TAG^{commit}" >/dev/null \
  || die "tag $TAG still not resolvable in $REPO_ROOT after fetch"

# Probe first so an unreachable host gets the actionable message instead of a
# half-uploaded bundle.
log "probing $ACTIVITY_DAEMON_WIN_USER@$ACTIVITY_DAEMON_WIN_HOST:$ACTIVITY_DAEMON_WIN_PORT"
win_ssh "echo ok" >/dev/null \
  || die "Windows build host unreachable — check firewall/VPN (ssh -i $ACTIVITY_DAEMON_WIN_KEY -p $ACTIVITY_DAEMON_WIN_PORT $ACTIVITY_DAEMON_WIN_USER@$ACTIVITY_DAEMON_WIN_HOST)"

# Bundle the tagged commit from local state — self-contained for HEAD plus
# the tag, scp'd over, no git network and no credentials on the box (#283).
# HEAD rides along so the bundle always clones cleanly even when HEAD is not
# the tag (the backfill dispatch builds the tag from a main checkout).
bundle_dir="$(mktemp -d)"
cleanup_bundle() { rm -rf "$bundle_dir"; }
trap cleanup_bundle EXIT
bundle_path="$bundle_dir/activity-daemon.bundle"
log "bundling $TAG (plus HEAD) from $REPO_ROOT"
git -C "$REPO_ROOT" bundle create "$bundle_path" HEAD "$TAG" >/dev/null \
  || { cleanup_bundle; die "git bundle create failed for $TAG"; }
log "bundle ready: $(du -h "$bundle_path" | cut -f1)"

log "ensuring remote build dir $ACTIVITY_DAEMON_WIN_BUILD_DIR"
win_ssh "New-Item -ItemType Directory -Force -Path '$ACTIVITY_DAEMON_WIN_BUILD_DIR' | Out-Null" \
  || { cleanup_bundle; die "could not create $ACTIVITY_DAEMON_WIN_BUILD_DIR on $ACTIVITY_DAEMON_WIN_USER@$ACTIVITY_DAEMON_WIN_HOST"; }

log "uploading bundle + windows-build.ps1 → $ACTIVITY_DAEMON_WIN_BUILD_DIR"
for f in "$bundle_path" "$PS1_SCRIPT"; do
  win_scp_to "$f" "$ACTIVITY_DAEMON_WIN_BUILD_DIR/" \
    || { cleanup_bundle; die "could not upload $(basename "$f") to $ACTIVITY_DAEMON_WIN_USER@$ACTIVITY_DAEMON_WIN_HOST"; }
done
cleanup_bundle

log "building $TAG on $ACTIVITY_DAEMON_WIN_USER@$ACTIVITY_DAEMON_WIN_HOST (git + rustup GNU toolchain bootstrap if missing + cargo build + --version smoke; the ps1 names the failing step)"
# Single-quoted PowerShell paths — the OpenSSH default shell on the box is
# Windows PowerShell 5.1, which would mangle cmd-style \" escaping.
win_ssh "powershell -NoProfile -ExecutionPolicy Bypass -File '$ACTIVITY_DAEMON_WIN_BUILD_DIR/windows-build.ps1' -Tag '$TAG' -BundlePath '$ACTIVITY_DAEMON_WIN_BUILD_DIR/activity-daemon.bundle' -BuildDir '$ACTIVITY_DAEMON_WIN_BUILD_DIR'" \
  || die "remote build failed — the ps1 log above names the failing step"

EXE_NAME="activity-daemon-windows-x86_64.exe"
mkdir -p "$DIST_DIR"
log "pulling $EXE_NAME into $DIST_DIR"
rm -f "$DIST_DIR/$EXE_NAME"
win_scp_from "$ACTIVITY_DAEMON_WIN_BUILD_DIR/repo/dist/$EXE_NAME" "$DIST_DIR/" \
  || die "could not pull $EXE_NAME from $ACTIVITY_DAEMON_WIN_USER@$ACTIVITY_DAEMON_WIN_HOST (built under $ACTIVITY_DAEMON_WIN_BUILD_DIR/repo/dist)"
[ -s "$DIST_DIR/$EXE_NAME" ] || die "pulled asset missing or empty: $DIST_DIR/$EXE_NAME"

# sha256 sidecar in the standard `hash  filename` format — the updater
# (crates/update) reads the first whitespace field, matching the Linux leg's
# sha256sum output.
(cd "$DIST_DIR" && sha256sum "$EXE_NAME" > "$EXE_NAME.sha256") \
  || die "could not checksum $EXE_NAME"

log "OK: $(du -h "$DIST_DIR/$EXE_NAME" | cut -f1) sha256=$(cut -d' ' -f1 "$DIST_DIR/$EXE_NAME.sha256")"
log "deliverable ready: $DIST_DIR/$EXE_NAME (+ .sha256) — smoke-verified on the box"
