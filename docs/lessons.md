# Lessons

Dev gotchas and tooling traps discovered while building activity-daemon.
One row per lesson, keep the lesson one line.

| Date | Lesson | Source |
|---|---|---|
| 2026-11-04 | `CreateIconFromResourceEx` takes ONE icon image (BMP bits, or a raw PNG = the Vista+ RT_ICON format) - never an ICONDIR/ICONDIRENTRY wrapper; wrapping a PNG in ICO headers silently fails to decode. | issue #35 tray icons |
| 2026-11-04 | `main` is branch-protected (PRs required, no merge commits) but owner pushes bypass; follow process.md's squash-merge so pushes stay clean. | issue #35 merge |
| 2026-11-04 | v0.1.3's compile-time blue-dot ICO failed `CreateIconFromResourceEx` on the owner machine (0x80070006, blank slot since #30 landed); explicit SM_CXSMICON/SM_CYSMICON sizes + raw-PNG decode (v0.1.4) decodes cleanly. | issue #35 tray icons |
| 2026-11-06 | PS 5.1 decodes charset-less JSON as ISO-8859-1 and the console codepage prints non-ASCII as `?` - hex-dump the raw API bytes before believing mojibake (the hub's UTF-8 titles were always correct; one "garbled" title was a real U+202E RTL mark). | issue #37 investigation |
| 2026-12-05 | windows-rs IMFSinkWriter has no SetOutputMediaType (that is IMFCaptureSink); the encoded target types go into MFCreateMPEG4MediaSink at creation, then only SetInputMediaType per stream. | issue #75 mp4 sink |
| 2026-12-05 | The MF Sink Writer picks the container from the file extension, so `.part` paths fail; mux via MFCreateMPEG4MediaSink on an MFCreateFile IMFByteStream instead (MF_TRANSCODE_CONTAINERTYPE_MP4 is absent from windows-rs bindings anyway). | issue #75 mp4 sink |
| 2026-12-05 | MFSetAttributeSize/MFSetAttributeRate are inline mfapi.h helpers missing from windows-rs - pack sizes/rates by hand into IMFAttributes::SetUINT64 as `(hi << 32) \| lo`. | issue #75 mp4 sink |
| 2026-12-05 | ureq `Request::send(reader)` streams the body as chunked transfer encoding (Content-Length only if you set the header yourself) - loopback fake hubs must parse chunked bodies, not read-to-EOF. | issue #78 fake-hub tests |
| 2026-12-05 | A healthy-but-empty WASAPI detection poll logged nothing by design - 5 days of startup-only audio.log read as a dead watcher; idle detection loops need a rate-limited "nothing found" warning to stay diagnosable. | issue #74 |
| 2026-12-05 | A test that keeps an open SQLite file handle in scope cannot `remove_dir_all` its temp dir on Windows (open files are undeletable); Linux CI passes the same code - drop or move the connection before cleanup. | issue #74 verification (refiner-timesheet worker tests) |
| 2026-12-05 | Gitea Actions matches ALL `runs-on` labels (GitHub pools match any-of) - the label must equal a registered runner label exactly; the devbox release runner registers {release, linux-amd64} (host mode), and the client leg needs a dedicated Windows runner labeled `windows-latest` (gh + Rust/MSVC + git). | issue #58 release pipeline |
| 2026-12-05 | An `EnumDisplayMonitors` callback that returns FALSE to stop early makes the API itself return FALSE - never gate success on its return value; check the collected state instead (or always return TRUE like watcher-screen). | issue #76 win_screen |
| 2026-12-05 | `cargo check --target x86_64-unknown-linux-gnu` from Windows dies in libsqlite3-sys (needs x86_64-linux-gnu-gcc for the C build script); the ubuntu gate runs in the WSL Ubuntu-24.04 toolchain instead (`wsl -e bash -lc` + `CARGO_TARGET_DIR=/tmp`). | issue #76 cross-platform care |
| 2026-12-17 | `urllib.request.Request(method=...)` sends the string verbatim on the wire - lowercase "get" gets HTTP 400 from the brain server; always uppercase the method. | issue #143 kb_backfill |
| 2026-12-17 | A `wsl -d ... -- bash -lc "nohup ... &"` background job dies when the wsl.exe session exits, and `~/assets` mkdir from such a session does not persist; use `systemd-run --user --unit=<name> --collect` for detached long jobs on the devbox WSL. | issue #143 transcription run |
