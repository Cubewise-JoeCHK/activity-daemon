# Dev process

## Per-issue dev loop

1. Pick an issue from the milestone.
2. Branch: `issue-N-slug` (e.g. `issue-4-window-watcher`).
3. Implement + tests. Contracts and defaults follow the ADR (issue #16) and
   docs/needs.md; log any new design decision as a comment on issue #16.
4. Local quality gate: `cargo fmt --all -- --check`, `cargo clippy
   --all-targets -- -D warnings`, `cargo test --workspace`.
5. CI must be green (windows + ubuntu matrix: fmt / clippy / test).
6. Merge (squash).
7. Close the issue with a summary comment: what landed, CI link, deviations.

## Release flow

1. Bump the workspace version in a `chore:` commit on `main`, push to
   GitHub, then push an annotated `vX.Y.Z` tag there (GitHub stays the
   source of truth).
2. The Gitea pull-mirror (git.joechowhk.internal) syncs the tag push and
   fires `.gitea/workflows/release.yml` on Gitea Actions (issue #58: the
   release pipeline runs on Gitea - zero GitHub Actions minutes).
3. The workflow builds the windows x86_64 CLI exe (`windows-latest`
   runner) and the linux x86_64 server binary (`release` runner), computes
   sha256 checksums, and publishes both pairs to the GitHub Release for
   the tag via the GitHub API (repo secret `GH_RELEASE_PAT`).
4. Releases feed auto-update (#17): the updaters detect a newer
   `releases/latest` on api.github.com and self-update from these
   artifacts - asset names are part of the updater contract, never rename
   them.

## Post-milestone retro

After closing a milestone, comment on the milestone answering:

1. Which data / features were actually used?
2. What was useless, and why did we otherwise think it would be needed?
3. Does docs/needs.md need updating?

The retro is the corrective loop between docs/needs.md and reality.
